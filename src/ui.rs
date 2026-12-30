mod approval;
mod attention;
mod changes;
mod clipboard;
mod command_popup;
mod commands;
pub mod crash;
mod editor;
mod file_popup;
mod files;
mod goodbye;
mod header;
mod help;
mod highlight;
mod history;
mod input;
mod messages;
mod model_label;
mod palette;
mod pointer;
mod restart;
mod retry;
mod sandbox;
mod screen;
mod tasks;
mod terminal;
pub mod theme;
mod toast;
mod turn;
mod undo;
mod update;
pub(crate) mod usage_meter;
mod user_command;
mod waiting;
mod workspace;

use std::collections::{HashMap, HashSet};
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::{
    Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::queue;
use ratatui::crossterm::terminal::{BeginSynchronizedUpdate, EndSynchronizedUpdate};
use ratatui::layout::{Constraint, Layout, Margin, Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span, Text};
use tokio::sync::Notify;
use unicode_width::UnicodeWidthStr;

use crate::attachment::{self, Attachment};
use crate::cli::{First, Launch};
use crate::client::{self, Client, Down, Reply, Restored, Update};
use crate::compact::TurnKind;
use crate::daemon;
use crate::daemon::spawn::{self, OpenError, Outdated};
use crate::llm::{self, Price, Usage};
use crate::prompt::SessionPrompt;
use crate::proto::Hello;
use crate::session::{
    self, ApprovalInfo, Command, CommandError, CommandResult, End, Envelope, ErrorCode, ImageIn,
    Level, ModelInfo, Outcome, Response, Show, SkillInfo, Snapshot, State, Topic, TurnSend,
    WaitMode, WaitingMessage,
};
use crate::signals;
use crate::skills::{self, SkillCatalog};
use crate::tasks::{TaskInfo, TaskState};
use crate::thread::command::Live;
use crate::thread::{ThreadId, ThreadStore};
use approval::{ApprovalPrompt, Choice};
use attention::{Attention, Channel, How, Now};
use clipboard::Clipboard;
use command_popup::CommandPopup;
use commands::Item;
use file_popup::FilePopup;
use goodbye::{Continue, Goodbye};
pub(crate) use header::tilde;
use header::{Header, Splash};
use history::History;
use input::{InputBox, Submission};
use messages::{MessageList, MouseResult, Role};
use model_label::{ModelLabel, ModelName};
use palette::{
    Choice as Pick, KeyStatus, ModelRow, Page, PageAction, Picker, Place, TextPage, ThreadRow,
};
use pointer::Pointer;
use terminal::{Next, TerminalEvents};
use theme::{ACCENT, MUTED, WARNING};
use toast::{Toast, ToastKind};
use turn::{Phase, TurnView};
use undo::UndoView;
use update::Updates;
use usage_meter::{ModelUsage, UsageMeter};
use workspace::WorkspaceLabel;

/// How long after an error of the terminal the signal may come that explains it
const HANGUP: Duration = Duration::from_millis(200);
/// How long a request may keep the screen waiting while the connection stands
const ANSWER: Duration = Duration::from_secs(5);
/// Events of the session are drawn at most this often: a reply streams in many small pieces, and drawing too often makes
/// the cursor flicker
const FRAME: Duration = Duration::from_millis(40);
/// A connection that is back sooner than this was not worth a word
const RECONNECT_QUIET: Duration = Duration::from_millis(300);
/// A key so soon after the one before belongs to what is being typed
const TYPING: Duration = Duration::from_millis(700);
/// What a request gets that can't wait for the connection to come back
const RECONNECTING: &str = "Reconnecting to this thread. Try again in a moment";

/// Why a command or a message has to wait
const REPLY_RUNNING: &str = "Wait until this reply finishes";
/// The same for a message, when the thread's process is from before messages could wait
const OLD_PROCESS: &str = "Wait until this reply finishes: this thread's background process is an older capy that takes no \
                           messages meanwhile";
const OLD_CANT_COMPACT: &str = "This thread's background process is an older capy that can't compact. It switches to this \
                                version when it is idle";
const STILL_SENDING: &str = "Your last message is still waiting for the connection";
/// Why there are no earlier threads
const NO_STORE: &str = "Threads aren't kept here (no HOME or CAPY_HOME)";

/// Whether a slash name ("/model") is one of the TUI's own commands. They win over a skill of the same name,
/// so the session leaves such a message unexpanded
pub(crate) fn is_builtin_command(slash_name: &str) -> bool {
    commands::is_builtin(slash_name)
}

/// The TUI: draws one session and sends it what the user does. `launch` says which thread it opens with.
/// `restore`: the state file of the version that restarted into this one (see restart.rs). `first`: what
/// happens as soon as the thread is there
pub fn run(launch: Launch, restore: Option<PathBuf>, first: First) -> io::Result<ExitCode> {
    crash::catch();
    let registry = &*llm::REGISTRY;
    let settings = registry.threads();
    let store = ThreadStore::from_env(settings.persist);
    // Without a capy home there is no place for sockets either
    let in_daemon = daemon::wanted(registry) && store.is_some();
    let cwd = std::env::current_dir()?;
    let mut notes = Vec::new();
    // Retention: old threads go at startup. Live ones are skipped; a problem never stops capy from starting
    if let Some(store) = &store
        && let Err(e) = store.prune(settings.keep_days, std::time::SystemTime::now())
    {
        notes.push(format!("⚠ Couldn't remove old threads: {e}"));
    }
    let restored = restore.as_deref().and_then(|file| {
        restart::read(file)
            .inspect_err(|e| {
                notes.push(format!(
                    "⚠ The input box from before the update couldn't be restored: {e:#}"
                ));
            })
            .ok()
    });
    // Don't drop the user into the shell after an update: go on with their draft in a new thread
    let anew =
        |e: &str| format!("⚠ Couldn't reopen the thread: {e}. This is a new one; try /resume");
    // Open the thread before the terminal is taken over, so a refusal is an ordinary error message
    let mut pick = false;
    let chosen = match launch {
        Launch::New => None,
        Launch::Pick => {
            pick = true;
            None
        }
        Launch::Continue | Launch::Resume(_) | Launch::Attach(_) => {
            let Some(store) = &store else {
                return Err(io::Error::other(
                    "no capy home to keep threads in (set HOME or CAPY_HOME)",
                ));
            };
            let wanted = match &launch {
                Launch::Resume(id) | Launch::Attach(id) => Some(id.as_str()),
                _ => None,
            };
            let project = crate::prompt::project_dir(&cwd);
            match crate::thread::pick(store, &project, wanted) {
                Ok(Some(id)) => {
                    // From any directory: what the TUI does here itself (`/new`, history) belongs to the thread's
                    if matches!(launch, Launch::Attach(_))
                        && let Some(meta) = store.meta(id)
                    {
                        // A missing one is reported when the thread is opened
                        let _ = std::env::set_current_dir(&meta.workspace_root);
                    }
                    Some(id)
                }
                Ok(None) => {
                    notes.push("No earlier thread in this project; this is a new one".to_string());
                    None
                }
                Err(e) if restored.is_some() => {
                    notes.push(anew(&e.to_string()));
                    None
                }
                Err(e) => return Err(io::Error::other(e.to_string())),
            }
        }
    };
    let mut thread = chosen;
    // Why there is no background process, although there should be one
    let mut without = None;
    let mut app = loop {
        if let Some(store) = store
            .as_ref()
            .filter(|_| in_daemon && without.is_none())
            .cloned()
        {
            match App::start_in_daemon(store, thread, home_dir(), notes.clone()) {
                Ok(app) => break app,
                Err(OpenError::NoDaemon(problem)) => without = Some(problem),
                Err(OpenError::Refused(problem)) if thread.is_some() && restored.is_some() => {
                    notes.push(anew(&problem));
                    thread = None;
                }
                Err(OpenError::Refused(problem)) => return Err(io::Error::other(problem)),
            }
            continue;
        }
        let resume = match (thread, &store) {
            (Some(id), Some(store)) => match session::open(store, id) {
                Ok(resume) => Some(resume),
                Err(e) if restored.is_some() => {
                    notes.push(anew(&e.to_string()));
                    None
                }
                Err(e) => return Err(io::Error::other(e.to_string())),
            },
            _ => None,
        };
        break App::start(Start {
            registry,
            prompt: SessionPrompt::capture()?,
            skills: None,
            home: home_dir(),
            store: store.clone(),
            resume,
            notes,
            #[cfg(test)]
            model: None,
            #[cfg(test)]
            manual: true,
        })?;
    };
    // Until here a signal just ends the process, and nothing has to be undone
    signals::watch(screen::give_back)?;
    if pick && let Err(e) = app.open_threads() {
        app.toast.show(ToastKind::Error, e);
    }
    match pick {
        // It is for the chosen thread
        true => app.after_choice = Some(first),
        false => app.begin(first, true),
    }
    if let Some(state) = restored {
        app.restore_ui(state);
    }
    if let Some(file) = &restore {
        restart::discard(file);
    }
    if let Some(problem) = without {
        app.toast.show(
            ToastKind::Error,
            format!(
                "Running without a background process ({problem}). This thread stops when you quit."
            ),
        );
    }
    let result = loop {
        let result = in_terminal(&mut app);
        if result.is_err() || signals::came() {
            break result;
        }
        if std::mem::take(&mut app.suspend) {
            screen::suspend(&app.runtime);
            continue;
        }
        if std::mem::take(&mut app.edit) {
            app.edit_message();
            continue;
        }
        if !app.is_restarting() {
            break result;
        }
        // Comes back only if the new version couldn't be started: carry on with this one
        app.restart(restart::exec);
    };
    if result.is_err() {
        // Drawing fails when the window was closed, and that signal comes at the same time
        let signal = async { tokio::time::timeout(HANGUP, signals::wait()).await };
        let _ = app.runtime.block_on(signal);
    }
    signals::leaving();
    let goodbye = app.leave(if signals::came() {
        End::Interrupted
    } else {
        End::Cancelled
    });
    // After the terminal is restored: stopping MCP servers can take a moment. A daemon stops its own
    if matches!(app.host, Host::Embedded(_)) {
        app.runtime.block_on(crate::mcp::shutdown());
    }
    if let Some(goodbye) = goodbye {
        let mut out = io::stdout();
        let styled = goodbye::styled(out.is_terminal(), std::env::var_os("NO_COLOR"));
        // Nobody reads it when the terminal is gone
        let _ = out.write_all(goodbye.text(styled).as_bytes());
    }
    if result.is_err() || signals::came() {
        // Dropping it would wait for the terminal's reader, which may never end (see TerminalEvents::stop)
        app.runtime.shutdown_background();
    }
    signals::exit_code().map_or(result.map(|()| ExitCode::SUCCESS), |code| Ok(code.into()))
}

/// Take over the terminal, run the App until it exits, and give the terminal back
fn in_terminal(app: &mut App) -> io::Result<()> {
    screen::wait_for_foreground(&app.runtime);
    if signals::came() {
        return Ok(());
    }
    // Giving it back resets them
    app.pointer = Pointer::default();
    app.attention.taken();
    // Before the terminal is taken: until somebody listens the signal stops this process right away
    let stops = screen::stops(&app.runtime)?;
    let title = llm::REGISTRY.tui().title;
    let result = screen::take(title).and_then(|mut terminal| app.run(&mut terminal, stops));
    screen::give_back();
    result
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(PathBuf::from)
}

/// What an App starts with
struct Start {
    registry: &'static llm::Registry,
    prompt: SessionPrompt,
    /// None: discover them (never in tests)
    skills: Option<SkillCatalog>,
    home: Option<PathBuf>,
    store: Option<ThreadStore>,
    resume: Option<session::Resume>,
    /// More startup lines for the message area (a failed prune, "no earlier thread")
    notes: Vec<String>,
    /// The model new threads start with, when not the registry's startup model (a scripted test model)
    #[cfg(test)]
    model: Option<&'static llm::Model>,
    /// Hand agent runs to the test instead of running the agent
    #[cfg(test)]
    manual: bool,
}

/// Where the App's threads run
enum Host {
    /// In this process
    Embedded(Box<Base>),
    /// Each in its daemon. The daemon has its own registry, prompt, skills and MCP servers
    Daemon(ThreadStore),
}

impl Host {
    /// Where threads are kept
    fn store(&self) -> Option<&ThreadStore> {
        match self {
            Host::Embedded(base) => base.store.as_ref(),
            Host::Daemon(store) => Some(store),
        }
    }

    /// Open a thread, or a new one, and connect to it. `current` is the model in use: a new thread keeps it, and an
    /// embedded one whose model is gone falls back to it. `warned`: what this TUI has shown of the warnings. The error is
    /// for the user
    fn open(
        &self,
        id: Option<ThreadId>,
        current: &CurrentModel,
        warned: &[String],
        runtime: &tokio::runtime::Runtime,
    ) -> Result<Client, String> {
        match self {
            Host::Embedded(base) => {
                let resume = match (id, &base.store) {
                    (Some(id), Some(store)) => {
                        Some(session::open(store, id).map_err(|e| e.to_string())?)
                    }
                    _ => None,
                };
                let config = base.config(resume, Some(current), Vec::new());
                client::embedded(config, Hello::tui(), runtime.handle()).map_err(|e| e.to_string())
            }
            Host::Daemon(store) => {
                let mut client = connect_daemon(store, id, runtime, Outdated::Refuse)
                    .map_err(|e| e.to_string())?;
                if id.is_none() {
                    // Mostly those from the start again. A new one is there when the config has changed since
                    let new = |warning: &String| !warned.contains(warning);
                    client.snapshot.warnings.retain(new);
                    let model = &client.snapshot.model;
                    if !current.is(model) || current.effort != model.effort.as_deref() {
                        // The model may be one only the old thread knew; then the default is fine
                        let _ = client.blocking(Command::SetModel {
                            model: current.name(),
                            effort: current.effort.map(str::to_string),
                            save: false,
                        });
                    }
                }
                Ok(client)
            }
        }
    }
}

/// Connect to the daemon of a thread, or of a new one, starting it if needed
fn connect_daemon(
    store: &ThreadStore,
    id: Option<ThreadId>,
    runtime: &tokio::runtime::Runtime,
    outdated: Outdated,
) -> Result<Client, OpenError> {
    let target = match id {
        Some(id) => spawn::Target::existing(store, id),
        None => spawn::Target::new_thread(),
    };
    let target = target.map_err(OpenError::Refused)?;
    runtime.block_on(spawn::open(store, &target, &Hello::tui(), outdated))
}

/// What every embedded session the App starts shares: a new thread's prompt and skills, where threads are kept, MCP
/// notices
struct Base {
    registry: &'static llm::Registry,
    prompt: SessionPrompt,
    skills: SkillCatalog,
    store: Option<ThreadStore>,
    notices: session::Notices,
    #[cfg(test)]
    model: Option<&'static llm::Model>,
    #[cfg(test)]
    manual: Option<std::sync::mpsc::Sender<session::ManualRun>>,
}

impl Base {
    /// A session's config. `current`: the model in use, which a new thread keeps (and the fallback for a resumed
    /// thread whose model is gone)
    fn config(
        &self,
        resume: Option<session::Resume>,
        current: Option<&CurrentModel>,
        warnings: Vec<String>,
    ) -> session::Config {
        let mut config =
            session::Config::new(self.registry, self.prompt.clone(), self.skills.clone());
        #[cfg(test)]
        if let Some(model) = self.model {
            config.model = model;
            config.effort = None;
        }
        if let Some(current) = current
            && let Some(model) = self.find(&current.name())
        {
            config.model = model;
            config.effort = current.effort.filter(|level| model.efforts.contains(level));
        }
        config.warnings = warnings;
        config.notices = Some(self.notices.clone());
        config.store = self.store.clone();
        config.resume = resume;
        #[cfg(test)]
        {
            config.manual = self.manual.clone();
            config.sandbox = sandbox_tests::sandbox();
        }
        // Tests bring their own: this one goes by the user's environment
        match cfg!(test) {
            true => config,
            false => config.sandboxed(),
        }
    }

    fn find(&self, name: &str) -> Option<&'static llm::Model> {
        #[cfg(test)]
        if let Some(model) = self.model.filter(|model| model.name() == name) {
            return Some(model);
        }
        self.registry.find(name)
    }
}

struct App {
    messages: MessageList,
    input: InputBox,
    /// The mouse pointer currently requested from the terminal; only re-sent when it changes
    pointer: Pointer,
    /// The title of the window, and notifications
    attention: Attention,
    clipboard: Clipboard,
    /// The notification in the top right corner ("Copied")
    toast: Toast,
    exit: bool,
    /// Leave the terminal until the shell continues this process (SIGTSTP)
    suspend: bool,
    /// Leave the terminal to the user's editor, with the message
    edit: bool,

    /// The session owns the conversation: the history sent to the model, the prompt snapshot, the skills, the
    /// model and its efforts, usage, the agent. The App only sends it commands and draws its events
    client: Client,
    /// Where `/new` and `/resume` open their threads
    host: Host,
    /// The state of the connection to the session
    link: LinkState,
    /// Requests that were made without a connection, or that the connection broke under
    waiting: Vec<(Sent, Reply)>,
    /// The thread shown, once it exists, and whether it is saved (only then is its id shown)
    thread: Option<(ThreadId, bool)>,
    /// Events up to this seq are a resumed thread's replay: the snapshot already counted their usage and model
    replayed_until: Option<u64>,
    /// Warnings that were shown, so that another process for the same config does not say them again
    warned: Vec<String>,
    /// `capy -r` with a message or a model: waits until a thread is chosen
    after_choice: Option<First>,
    /// The models and whether they have a key, while the thread has no messages
    keys: Vec<session::ModelRow>,
    /// The loaded skills' names and descriptions, for the command popup
    skills: Vec<SkillInfo>,
    /// What the user sent before in this project, for Up/Down in the input box. Not the conversation (the session has it)
    inputs: History,
    /// The current model, as the session last reported it
    model: CurrentModel,
    /// The current model in the right corner of the input box's top border: click to open the model page
    model_label: ModelLabel,
    /// The open page of the command palette, in front of the command list. An approval hides it until it's answered
    page: Option<OpenPage>,
    /// The slash-command palette over the message area. Its rows follow the input box's text; this keeps the selection
    command_popup: CommandPopup,
    /// The list of files that `@` opens
    file_popup: FilePopup,
    /// Something that works for this App, beside the session, has news: the loop looks after it then
    news: Arc<Notify>,
    /// Token totals accumulated this session from its usage events, one entry per model in order of first use
    usage: Vec<(UsageModel, Usage)>,
    /// The usage meter on the input box's top border: click to toggle tokens/cost, hover for the breakdown
    usage_meter: UsageMeter,
    /// tokio runtime: the session and its network requests run on it.
    /// The UI loop itself stays synchronous and only exchanges messages with the session
    runtime: tokio::runtime::Runtime,
    /// A turn is running. None = idle, a new message can be sent
    running: Option<RunningTurn>,
    /// The command that the user runs themself
    own_command: Option<user_command::Running>,
    /// The background tasks that run, by number
    tasks: Vec<TaskInfo>,
    /// The messages that wait, as the session last reported them (see waiting.rs)
    queue: Vec<WaitingMessage>,
    /// What the thread's process can do (proto.rs)
    capabilities: Vec<String>,
    /// None: from a process without one
    sandbox: Option<crate::sandbox::Info>,
    /// What `/allow` was given when it asked back. The same once more is a yes
    unsure: Option<String>,
    /// When something was typed last: a panel that comes up under the user's fingers doesn't take their keys
    typed: Option<Instant>,
    /// Those the user stopped here, until they have ended
    stopping: Vec<u64>,
    /// The part of `usage` that is the sub-agents'
    agents_usage: Vec<(UsageModel, Usage)>,
    /// When the open page about tasks was last brought up to date
    refreshed: Instant,
    /// The question before quitting would stop a background task. In front of everything
    quitting: Option<Picker>,
    /// How the running turn is shown
    turn: TurnView,
    /// What `/undo` asks, and what it took off the screen
    undo: UndoView,
    /// The status on the input box's border as drawn last time; only redraw when it changes
    drawn_status: Option<Status>,
    /// The seconds the only background task has run, as drawn last time
    drawn_task_time: Option<u64>,
    /// The same for the line about a failed request
    drawn_retry: Option<retry::Shown>,
    /// The startup animation that draws the header at the top of the message area
    splash: Splash,
    /// The working directory as the header shows it (home as ~). Fixed for the session
    header_dir: String,
    /// The user's, for paths and names. Tests have their own
    home: Option<PathBuf>,
    /// The working directory and git branch on the input box's bottom border
    workspace: WorkspaceLabel,
    /// The update watcher and the label `↑ 0.4.0`. Client side: it is about this executable, not the session
    updates: Updates,
    /// The line about an update capy can't install itself, until it can go into the message area
    update_hint: Option<String>,
    /// `/update` was accepted: leave the terminal and restart into the new version
    restart: Option<restart::Restart>,
    /// Agent runs the session hands to tests instead of running the agent; kept so they stay open
    #[cfg(test)]
    _manual_runs: std::sync::mpsc::Receiver<session::ManualRun>,
}

/// The connection to the session, as the client last reported it
#[derive(Debug, Clone, Copy, PartialEq)]
enum LinkState {
    Up,
    /// It broke, and the client is getting it back
    Reconnecting {
        since: Instant,
        /// The thread's process had been stopped, and a request asked for a new one
        wanted: bool,
    },
    /// The client isn't trying. The message area says why
    Down,
}

/// A request that has to reach the session, however long the connection is away
enum Sent {
    /// What to put back into the input box if it is refused
    Message(Submission),
    Cancel,
    Answer {
        approval_id: u64,
        call_id: String,
        allowed: bool,
    },
    /// The model of a thread that has no message yet, for its new process
    Model,
    /// A waiting message is taken back
    Take,
    /// What the open page shows
    Refresh,
    /// Which models have a key, for the start screen
    Keys,
    /// What `/undo` would do. `again`: after it was something else
    UndoPreview {
        again: bool,
    },
    Undo,
    Redo,
    /// What the user ran themself
    UserRan,
    /// The page of `/diff` opens with it
    Diff,
}

/// What the left of the input box's top border says
#[derive(Debug, Clone, PartialEq)]
enum Status {
    Reconnecting,
    /// What the turn does, for so many seconds
    Phase(Phase, u64),
    Compacting(u64),
    /// The user's own command, for so many seconds
    Command(u64),
}

/// A page of the command palette that is open
struct OpenPage {
    page: Page,
    /// The input box's first line, when the page was chosen in the command list for it: Esc goes back there, and
    /// choosing something takes the line away. None: opened directly, so there's nothing to go back to
    line: Option<String>,
    /// The page it was opened from, for Esc
    below: Option<Box<OpenPage>>,
}

/// A turn the session is running
#[derive(Default)]
struct RunningTurn {
    /// It is `/compact`, not an answer
    compact: bool,
    /// The session is waiting for the user's approval
    approval: Option<Approval>,
}

/// An approval waiting for the user's answer
struct Approval {
    /// The session's id for it, to answer with
    id: u64,
    /// Which tool call
    call_id: String,
    /// The panel shown in place of the input box
    prompt: ApprovalPrompt,
}

/// The current model, from the session's ModelInfo. The label and the pages take effort levels as
/// &'static str, so they're interned
struct CurrentModel {
    provider: String,
    id: String,
    effort: Option<&'static str>,
    efforts: &'static [&'static str],
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "the session checks vision; tests look at it")
    )]
    vision: bool,
}

impl CurrentModel {
    fn new(info: &ModelInfo) -> Self {
        Self {
            provider: info.provider.clone(),
            id: info.id.clone(),
            effort: info.effort.as_deref().map(intern),
            efforts: intern_levels(&info.efforts),
            vision: info.vision,
        }
    }

    /// provider/id
    fn name(&self) -> String {
        format!("{}/{}", self.provider, self.id)
    }

    fn is(&self, info: &ModelInfo) -> bool {
        self.provider == info.provider && self.id == info.id
    }
}

/// A model in the usage table
#[derive(Clone)]
struct UsageModel {
    /// provider/id
    name: String,
    id: String,
    price: Price,
}

impl App {
    #[cfg(test)]
    fn new() -> io::Result<Self> {
        Self::with_registry(&llm::REGISTRY)
    }

    #[cfg(test)]
    fn with_registry(registry: &'static llm::Registry) -> io::Result<Self> {
        let (prompt, home) = tests::workspace();
        Self::with_registry_and_skills(registry, prompt, Some(&home), SkillCatalog::default())
    }

    #[cfg(test)]
    fn with_registry_and_skills(
        registry: &'static llm::Registry,
        prompt: SessionPrompt,
        home: Option<&std::path::Path>,
        skills: SkillCatalog,
    ) -> io::Result<Self> {
        Self::start(Start {
            registry,
            prompt,
            skills: Some(skills),
            home: home.map(std::path::Path::to_path_buf),
            store: None,
            resume: None,
            notes: Vec::new(),
            model: None,
            manual: true,
        })
    }

    fn start(start: Start) -> io::Result<Self> {
        let Start {
            registry,
            prompt,
            skills,
            home,
            store,
            resume,
            notes,
            #[cfg(test)]
                model: test_model,
            #[cfg(test)]
            manual,
        } = start;
        // Tests build whole Apps; they must never read or write the real ~/.capy
        let skills = skills.unwrap_or_else(|| {
            let external = skills::external_skills_enabled(
                registry.external_skills(),
                std::env::var_os("CAPY_DISABLE_EXTERNAL_SKILLS").as_deref(),
            );
            SkillCatalog::discover(
                prompt.workspace_root(),
                prompt.git_root(),
                crate::paths::Home::from_env().as_ref(),
                home.as_deref(),
                external,
            )
        });
        let runtime = tokio::runtime::Runtime::new()?;
        // MCP is process-wide: it starts here, in the process that hosts the session, and each session the App
        // runs passes its notices on
        let mcp = crate::mcp::start(runtime.handle());
        let mut warnings: Vec<String> = [
            registry.warning.clone(),
            skills.warning().map(str::to_string),
            mcp.warning,
        ]
        .into_iter()
        .flatten()
        .collect();
        warnings.extend(notes);
        let notices = session::Notices::start(mcp.notices);
        // Tests don't run the agent from an App unless they ask: the session hands each run to them instead
        #[cfg(test)]
        let (manual, manual_runs) = {
            let (sender, runs) = std::sync::mpsc::channel();
            (manual.then_some(sender), runs)
        };
        let base = Base {
            registry,
            prompt,
            skills,
            store,
            notices,
            #[cfg(test)]
            model: test_model,
            #[cfg(test)]
            manual,
        };
        let config = base.config(resume, None, warnings);
        let client =
            client::embedded(config, Hello::tui(), runtime.handle()).map_err(io::Error::other)?;
        Ok(Self::with_client(
            client,
            Host::Embedded(Box::new(base)),
            runtime,
            home,
            #[cfg(test)]
            manual_runs,
        ))
    }

    /// Show thread `id`, or a new one, from its daemon. `notes` go to the message area
    fn start_in_daemon(
        store: ThreadStore,
        id: Option<ThreadId>,
        home: Option<PathBuf>,
        notes: Vec<String>,
    ) -> Result<Self, OpenError> {
        let runtime = tokio::runtime::Runtime::new()
            .map_err(|e| OpenError::Refused(format!("couldn't start the async runtime: {e}")))?;
        let mut client = connect_daemon(&store, id, &runtime, Outdated::Announce)?;
        client.snapshot.warnings.extend(notes);
        Ok(Self::with_client(
            client,
            Host::Daemon(store),
            runtime,
            home,
            #[cfg(test)]
            std::sync::mpsc::channel().1,
        ))
    }

    /// An App drawing the thread `client` is connected to
    fn with_client(
        client: Client,
        host: Host,
        runtime: tokio::runtime::Runtime,
        home: Option<PathBuf>,
        #[cfg(test)] manual_runs: std::sync::mpsc::Receiver<session::ManualRun>,
    ) -> Self {
        let snapshot = &client.snapshot;

        // Tests build whole Apps; they must never read or write the real ~/.capy
        let path = if cfg!(test) {
            None
        } else {
            History::default_path()
        };
        let inputs = History::load(path, &snapshot.project_dir);
        let header_dir = header::shown_dir(&snapshot.workspace_root, home.as_deref());
        // Tests would see the checkout's branch
        let workspace = WorkspaceLabel::new(
            snapshot.workspace_root.clone(),
            header_dir.clone(),
            !cfg!(test),
        );
        let model = CurrentModel::new(&snapshot.model);
        // No splash in tests (they look at the finished header), nor with CAPY_NO_SPLASH set to anything
        let splash =
            Splash::new(!cfg!(test) && header::splash_wanted(std::env::var_os("CAPY_NO_SPLASH")));
        // Tests build whole Apps; they must never check for updates or touch ~/.capy
        let updates = if cfg!(test) {
            Updates::default()
        } else {
            Updates::new(crate::update::Context::new(), runtime.handle())
        };
        let channel = Channel::of(|name| std::env::var(name).ok());
        let mut app = App {
            messages: MessageList::default(),
            input: InputBox::default(),
            pointer: Pointer::default(),
            attention: Attention::new(llm::REGISTRY.tui(), channel),
            clipboard: Clipboard::default(),
            toast: Toast::default(),
            exit: false,
            suspend: false,
            edit: false,
            client,
            host,
            link: LinkState::Up,
            waiting: Vec::new(),
            thread: None,
            replayed_until: None,
            warned: Vec::new(),
            after_choice: None,
            keys: Vec::new(),
            skills: Vec::new(),
            inputs,
            model,
            model_label: ModelLabel::default(),
            page: None,
            command_popup: CommandPopup::default(),
            file_popup: FilePopup::default(),
            news: Arc::default(),
            usage: Vec::new(),
            usage_meter: UsageMeter::default(),
            runtime,
            running: None,
            own_command: None,
            tasks: Vec::new(),
            sandbox: None,
            unsure: None,
            typed: None,
            stopping: Vec::new(),
            agents_usage: Vec::new(),
            queue: Vec::new(),
            capabilities: Vec::new(),
            refreshed: Instant::now(),
            quitting: None,
            turn: TurnView::default(),
            undo: UndoView::default(),
            drawn_status: None,
            drawn_task_time: None,
            drawn_retry: None,
            splash,
            workspace,
            header_dir,
            home,
            updates,
            update_hint: None,
            restart: None,
            #[cfg(test)]
            _manual_runs: manual_runs,
        };
        app.adopt();
        app
    }

    /// Take over the state of the session `client` now talks to: its snapshot, then its replayed events, fed
    /// through the same code live events go through
    fn adopt(&mut self) {
        self.link = LinkState::Up;
        self.waiting.clear();
        self.keys.clear();
        self.capabilities = self.client.capabilities.clone();
        self.show(self.client.snapshot.clone());
        self.receive_events();
        // Tests would see the developer's keys
        if !cfg!(test) && !self.messages.has_conversation() {
            self.ask_for_keys();
        }
        self.update_header();
        let project = &self.client.snapshot.project_dir;
        let project = attention::project_name(project, self.home.as_deref());
        self.attention.attached(project, self.now(), Instant::now());
    }

    /// What the thread does, for somebody who isn't looking
    fn now(&self) -> Now {
        match self.running.as_ref().map(|running| &running.approval) {
            None => Now::Idle,
            Some(None) => Now::Working,
            Some(Some(approval)) => Now::Asking(approval.id),
        }
    }

    /// What the terminal has to hear now: another title, or that the user is wanted
    fn news(&mut self, at: Instant) -> String {
        let now = self.now();
        let approval = self.running.as_ref().and_then(|r| r.approval.as_ref());
        let question = || approval.map_or_else(String::new, |a| a.prompt.question());
        self.attention.follow(now, question, at)
    }

    fn call_user(&mut self) -> io::Result<()> {
        let said = self.news(Instant::now());
        if said.is_empty() {
            return Ok(());
        }
        let mut out = screen::Out::default();
        out.write_all(said.as_bytes())?;
        out.flush()
    }

    /// Ask the thread's process which models have a key: it is the one that needs them
    fn ask_for_keys(&mut self) {
        if let Ok(reply) = self.client.start(&Command::ModelsList) {
            self.waiting.push((Sent::Keys, reply));
        }
    }

    /// The start screen says it when the current model has no key, before somebody types a long message for nothing
    /// Returns whether that changed
    fn update_no_key(&mut self) -> bool {
        let row = self.keys.iter().find(|row| self.model.is(&row.model));
        let missing = row.is_some_and(|row| row.key == session::KeyStatus::Missing);
        let new = self.running.is_none() && !self.messages.has_conversation();
        let model = llm::REGISTRY.find(&self.model.name());
        let no_key = model.filter(|_| missing && new).map(|model| {
            llm::REGISTRY.no_key(model, |other| {
                let same = |row: &&session::ModelRow| {
                    (&row.model.provider, &row.model.id) == (&other.provider, &other.id)
                };
                let row = self.keys.iter().find(same);
                row.is_some_and(|row| row.key == session::KeyStatus::Found)
            })
        });
        self.messages.set_no_key(no_key)
    }

    /// Start the screen over from a snapshot. The thread's events follow
    fn show(&mut self, snapshot: Snapshot) {
        self.messages = MessageList::default();
        self.turn = TurnView::default();
        self.undo = UndoView::default();
        self.page = None;
        self.file_popup.forget();
        self.thread_is(snapshot.thread_id.map(|id| (id, true)));
        self.replayed_until = snapshot.last_seq;
        self.skills = snapshot.skills;
        self.model = CurrentModel::new(&snapshot.model);
        let rows = |rows: Vec<session::UsageRow>| {
            let row = |row: session::UsageRow| {
                let model = UsageModel {
                    name: row.model,
                    id: row.id,
                    price: row.price,
                };
                (model, row.usage)
            };
            rows.into_iter().map(row).collect()
        };
        self.usage = rows(snapshot.usage);
        self.agents_usage = rows(snapshot.agents_usage);
        self.stopping.clear();
        self.usage_meter.web_requests = snapshot.web_requests;
        self.usage_meter.context = snapshot.context;
        self.running = (snapshot.state != State::Idle).then(RunningTurn::default);
        self.quitting = None;
        self.sandbox = snapshot.sandbox;
        self.show_waiting(snapshot.queue, snapshot.tasks);
        for warning in snapshot.warnings {
            self.warn(warning);
        }
    }

    /// A warning from the thread's process, in the message area
    fn warn(&mut self, warning: String) {
        if !self.warned.contains(&warning) {
            self.warned.push(warning.clone());
        }
        self.messages.push_local(Role::Assistant, warning);
    }

    fn thread_is(&mut self, thread: Option<(ThreadId, bool)>) {
        self.thread = thread;
        let saved = thread.filter(|(_, saved)| *saved);
        crash::thread_is(saved.and_then(|(id, _)| Some((self.host.store()?.clone(), id))));
    }

    /// What waits and what runs, from a snapshot
    fn show_waiting(&mut self, queue: Vec<WaitingMessage>, tasks: Vec<TaskInfo>) {
        self.queue = queue;
        self.tasks = tasks;
        self.tasks.retain(|task| task.state == TaskState::Running);
    }

    /// Whether the thread's process has this capability
    fn can(&self, capability: &str) -> bool {
        self.capabilities.iter().any(|c| c == capability)
    }

    /// Whether the thread is on disk, so that it can be opened again
    fn is_saved(&self) -> bool {
        self.thread.is_some_and(|(_, saved)| saved)
    }

    /// The TUI is about to exit: let go of the thread. An embedded turn is stopped (`end` says how that is recorded), the
    /// journal flushed and the thread released. A daemon goes on with its turn. Returns what to print
    fn leave(&mut self, end: End) -> Option<Goodbye> {
        self.receive_events();
        self.leave_command();
        let saved = self
            .thread
            .filter(|(_, saved)| *saved)
            .and_then(|(id, _)| Some((self.host.store()?, id)));
        let command =
            saved.and_then(|(store, id)| goodbye::command(store, id, home_dir().as_deref()));
        // Without a connection nobody knows what the process does, or whether there is one
        let connected = self.client.is_remote() && self.link == LinkState::Up;
        let running = connected
            && (self.running.is_some() || !self.tasks.is_empty())
            && saved.is_some_and(|(store, id)| store.is_live(id));
        if connected && !self.is_saved() && self.running.is_some() {
            // Nothing on disk names this thread, so nobody could come back to it
            let _ = self.request(Command::TurnCancel);
        }
        self.client.end_blocking(end);
        let unsent = !running && self.sending();
        let thread = command.map(|command| Continue { command, running });
        (unsent || thread.is_some()).then_some(Goodbye { unsent, thread })
    }

    /// Show another session: the current one is closed (its thread flushed and released) and the new one adopted
    fn switch_to(&mut self, client: Client) {
        let old = std::mem::replace(&mut self.client, client);
        old.close_blocking();
        self.adopt();
    }

    /// `/new`: a fresh thread on the current model
    fn new_thread(&mut self) -> Result<(), String> {
        if self.leaving_stops_tasks() {
            return Err(tasks::leaving_stops(&self.tasks));
        }
        let client = self
            .host
            .open(None, &self.model, &self.warned, &self.runtime)?;
        self.switch_to(client);
        self.toast.show(ToastKind::Success, "New thread");
        Ok(())
    }

    /// `/resume`: the page with this project's threads
    fn open_threads(&mut self) -> Result<(), String> {
        let store = self.host.store().ok_or(NO_STORE)?;
        let rows = store
            .list_project(&self.client.snapshot.project_dir)
            .map_err(|e| format!("Couldn't list threads: {e}"))?;
        let now = crate::thread::now_ms();
        let current = self.thread.map(|(id, _)| id);
        let rows = rows
            .into_iter()
            .map(|row| ThreadRow {
                id: row.meta.id,
                when: crate::thread::ago(row.meta.updated_ms, now),
                title: crate::thread::command::title(&row.meta.title, 80),
                model: row.meta.model.clone().unwrap_or_default(),
                live: Live::of(store, &row)
                    .filter(|_| Some(row.meta.id) != current)
                    .map(|live| live.label()),
                current: Some(row.meta.id) == current,
            })
            .collect();
        self.open_page(Page::Picker(Picker::threads(rows)));
        Ok(())
    }

    /// `/resume ID`: a unique prefix names the thread
    fn resume_by_prefix(&mut self, prefix: &str) -> Result<(), String> {
        let store = self.host.store().ok_or(NO_STORE)?;
        let id = store.resolve(prefix).map_err(|e| e.to_string())?;
        self.resume_thread(id)
    }

    /// Replace the conversation with thread `id`. It is opened first, so a refusal (another process has it)
    /// leaves the current one as it was
    fn resume_thread(&mut self, id: ThreadId) -> Result<(), String> {
        if self.running.is_some() {
            return Err(REPLY_RUNNING.to_string());
        }
        if self.thread.map(|(current, _)| current) == Some(id) {
            self.toast
                .show(ToastKind::Success, "Already in this thread");
            return Ok(());
        }
        if self.leaving_stops_tasks() {
            return Err(tasks::leaving_stops(&self.tasks));
        }
        let client = self
            .host
            .open(Some(id), &self.model, &self.warned, &self.runtime)?;
        self.switch_to(client);
        self.toast
            .show(ToastKind::Success, format!("Resumed thread {}", id.short()));
        Ok(())
    }

    fn run(
        &mut self,
        terminal: &mut screen::Terminal,
        stops: tokio::signal::unix::Signal,
    ) -> io::Result<()> {
        let mut events = TerminalEvents::start(self.runtime.handle(), stops);
        let result = self.run_loop(terminal, &mut events);
        // Before the terminal is given back: the reader must not take what is typed after this
        events.stop(&self.runtime);
        result
    }

    /// Draw, wait for something to happen, take it in, until the user leaves. Nothing here wakes up on a schedule: the
    /// client says when the session sent something, and what is timed (an animation, the seconds counter) says when it
    /// is due
    fn run_loop(
        &mut self,
        terminal: &mut screen::Terminal,
        events: &mut TerminalEvents,
    ) -> io::Result<()> {
        // Whether to redraw this round. Every draw makes ratatui show and move the cursor again, so don't draw when
        // nothing changed
        let mut redraw = true;
        let mut drawn = Instant::now();
        let test_panic = crash::wanted_by_test();
        // The splash's clock starts now, right before the first draw
        self.splash.start();
        while !self.exit && !self.suspend && !self.edit {
            // Auto-scroll while drag-selecting at the edge runs on time: check every round whether it's due.
            // It's here rather than only when a timeout passed, because with the mouse moving events keep coming and the timeout never happens
            self.messages.on_tick();
            if let Some(open) = &mut self.page {
                open.page.on_tick();
            }
            if self.receive_events() {
                redraw = true;
            }
            if self.take_held() {
                redraw = true;
            }
            if self.begin_after_choice() {
                redraw = true;
            }
            if self.turn.tick(&mut self.messages) {
                redraw = true;
            }
            if self.update_command() {
                redraw = true;
            }
            if self.update_agents() {
                redraw = true;
            }
            self.refresh_page();
            if self.receive_updates() {
                redraw = true;
            }
            if self.file_popup.receive() {
                redraw = true;
            }
            // A new splash frame is due, or the model changed: the header changed, draw it.
            // Waking on a timeout for a splash frame comes back here, so the frame is picked up before drawing
            if self.update_header() {
                redraw = true;
            }
            self.call_user()?;
            if redraw {
                draw(terminal, |frame| self.render(frame))?;
                drawn = Instant::now();
            }

            let news = (&self.client, &*self.news);
            let next = events.next(news, drawn + FRAME, self.next_wakeup());
            let next = self.runtime.block_on(next);
            redraw = match next {
                Next::Terminal(event) => {
                    match event? {
                        Event::Key(key) if key.code == KeyCode::F(12) && test_panic.is_some() => {
                            let place = test_panic.as_deref().unwrap_or_default();
                            crash::test(place, terminal, &self.runtime);
                        }
                        Event::Key(key) if key.kind == KeyEventKind::Press => self.on_key(key),
                        Event::Mouse(mouse) => self.on_mouse(mouse)?,
                        Event::Paste(text) => self.on_paste(text),
                        Event::FocusGained => self.attention.front(true),
                        Event::FocusLost => self.attention.front(false),
                        _ => {}
                    }
                    true
                }
                // The next round takes it in, and draws if there is anything to see
                Next::News => false,
                Next::Stop => {
                    self.suspend = true;
                    false
                }
                Next::Panic => {
                    if let Some(report) = crash::news() {
                        let text = format!("A part of capy crashed. The report: {report}");
                        self.toast.show(ToastKind::Error, text);
                    }
                    true
                }
                // Redraw if a notification is animating, auto-scroll is running or the status changed
                Next::Timeout => {
                    self.toast.next_frame().is_some()
                        || self.next_autoscroll().is_some()
                        || self.status() != self.drawn_status
                        || self.turn.retry_shown() != self.drawn_retry
                        || self.task_time() != self.drawn_task_time
                }
                Next::Signal | Next::Closed => return Ok(()),
            };
        }
        Ok(())
    }

    /// The longest wait before waking up to redraw. None = nothing timed, wait for events
    fn next_wakeup(&self) -> Option<Duration> {
        let reconnecting = match self.link {
            LinkState::Reconnecting { since, .. } => RECONNECT_QUIET.checked_sub(since.elapsed()),
            LinkState::Up | LinkState::Down => None,
        };
        [
            self.toast.next_frame(),
            self.next_autoscroll(),
            self.turn.next_second(),
            self.next_agent_second(),
            self.next_command_look(),
            tasks::only(&self.tasks).map(|ms| Duration::from_millis(1000 - ms % 1000)),
            self.next_refresh(),
            reconnecting,
            self.updates.next_wakeup(),
            self.splash.next_frame(),
            self.attention.next(Instant::now()),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// When a selection dragged past the edge scrolls on: in the message area or on the open page
    fn next_autoscroll(&self) -> Option<Duration> {
        let page = self.page.as_ref().and_then(|open| open.page.next_tick());
        page.or_else(|| self.messages.next_tick())
    }

    /// What the input box's border says now
    fn status(&self) -> Option<Status> {
        match self.link {
            LinkState::Reconnecting { since, .. } if since.elapsed() >= RECONNECT_QUIET => {
                Some(Status::Reconnecting)
            }
            _ => {
                let compacting = self.turn.compacting_seconds().map(Status::Compacting);
                let phase = self.turn.phase();
                let turn = phase.map(|(phase, s)| Status::Phase(phase.clone(), s));
                let command = self.command_seconds().map(Status::Command);
                compacting.or(turn).or(command)
            }
        }
    }

    fn task_time(&self) -> Option<u64> {
        tasks::only(&self.tasks).map(|ms| ms / 1000)
    }

    /// Bring the header up to date: the splash frame due now, the current model. Returns whether it changed
    fn update_header(&mut self) -> bool {
        let header = Header {
            model: self.model.id.to_string(),
            dir: self.header_dir.clone(),
            thread: self
                .thread
                .filter(|(_, saved)| *saved)
                .map(|(id, _)| id.short()),
            frame: self.splash.frame(),
        };
        let changed = self.messages.set_header(header);
        self.update_no_key() || changed
    }

    fn on_key(&mut self, key: KeyEvent) {
        // Any key ends the splash, and is then handled as usual: a typed character still lands in the input box
        self.splash.skip();
        // Sent: a panel that comes up now is answered, not typed over
        if key.code == KeyCode::Enter && !self.is_asking() {
            self.typed = None;
        }
        match key.code {
            // In raw mode the terminal doesn't turn Ctrl+C into an interrupt signal; it's an ordinary key: c + CONTROL
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                match self.own_command {
                    Some(_) => self.stop_command(),
                    None => self.quit(),
                }
            }
            _ if self.quitting.is_some() => {
                if let Some(question) = &mut self.quitting {
                    let action = question.handle_key(key);
                    self.answer_quit(action);
                }
            }
            // The panel came up while the user was typing: what they type isn't an answer
            _ if self.is_asking() && self.is_typing() => {
                if matches!(key.code, KeyCode::Char(_) | KeyCode::Backspace) {
                    self.typed = Some(Instant::now());
                    self.input.handle_key(key);
                }
            }
            _ if self.undo.panel.is_some() => {
                let panel = self.undo.panel.as_mut();
                if let Some(answer) = panel.and_then(|panel| panel.handle_key(key)) {
                    self.answer_undo(answer);
                }
            }
            // While the agent waits for approval, keys go to the approval panel, not the input box
            _ if self.is_asking() => {
                if let Some(choice) = self.approval_mut().and_then(|a| a.prompt.handle_key(key)) {
                    self.answer(choice);
                }
            }
            // While a page of the command palette is open, keys go to it; the input box keeps its text for when it closes
            _ if self.page.is_some() => {
                if let Some(open) = &mut self.page {
                    let action = open.page.handle_key(key);
                    self.act(action);
                }
            }
            // While the command popup is open it takes ↑↓, Ctrl+P/N, Tab, Enter and Esc, ahead of the history and of
            // Esc's cancel; everything else, typing included, still goes to the input box
            _ if self.popup_key(key) => {}
            // The list of files takes the same keys
            _ if self.files_key(key) => {}
            // Ctrl+V pastes an image. ⌘V, handled by the terminal itself, only sends the clipboard's text;
            // when the clipboard holds an image the terminal sends nothing, so we ask the system clipboard ourselves
            KeyCode::Char('v') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.paste_clipboard()
            }
            // The message in the user's editor. The command list's filter isn't one
            KeyCode::Char('g') if key.modifiers == KeyModifiers::CONTROL => {
                self.edit = !self.filtering();
            }
            // The user's own command, or the running turn. Then the command line becomes a message again
            KeyCode::Esc if self.own_command.is_some() => self.stop_command(),
            KeyCode::Esc if self.running.is_some() => self.cancel(),
            KeyCode::Esc if self.input.is_shell() => self.input.set_shell(false),
            // Page the message area. TextArea also uses PageUp/PageDown to scroll itself by default, so intercept them here
            KeyCode::PageUp => self.messages.page_up(),
            KeyCode::PageDown => self.messages.page_down(),
            // With nothing typed, the last message that waits comes back before the history does
            KeyCode::Up if key.modifiers.is_empty() && self.take_last() => {}
            // Plain Up/Down go through earlier inputs when the box is empty or showing one; otherwise they move the cursor
            KeyCode::Up | KeyCode::Down
                if key.modifiers.is_empty()
                    && self
                        .input
                        .recall(key.code == KeyCode::Up, self.inputs.entries()) => {}
            KeyCode::Enter if key.modifiers.is_empty() && self.input.is_shell() => {
                self.run_command_line();
            }
            // Nothing completes it, and a tab character is never meant
            KeyCode::Tab if self.input.is_shell() => {}
            // A command doesn't send the box: what's below its line is a draft to keep. (Shift+Enter and Alt+Enter
            // are newlines)
            KeyCode::Enter
                if !key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT)
                    && self.run_first_line() => {}
            // While a reply runs, Tab keeps the message for after it. A command is for capy either way
            KeyCode::Tab if key.modifiers.is_empty() && self.running.is_some() => {
                if !self.run_first_line()
                    && let Some(submission) = self.input.submit()
                {
                    self.submit(submission, WaitMode::Queue);
                }
            }
            // All other keys go to the input box. Its first line is the open command list's filter
            _ => {
                let submission = match self.filtering() {
                    true => self.input.handle_filter_key(key),
                    false => self.input.handle_key(key),
                };
                if matches!(key.code, KeyCode::Char(_)) {
                    self.typed = Some(Instant::now());
                    self.typed_in_box();
                }
                if let Some(submission) = submission {
                    self.submit(submission, WaitMode::Steer);
                }
            }
        }
    }

    /// The last key was a moment ago
    fn is_typing(&self) -> bool {
        self.typed.is_some_and(|at| at.elapsed() < TYPING)
    }

    /// Send what the input box gave up. Recorded when sent, even if send then refuses it: it was typed and sent
    fn submit(&mut self, submission: Submission, mode: WaitMode) {
        // One that begins with "!" is a command there. It was sent, so it isn't one: the blank tells
        let blank = if submission.text.starts_with('!') {
            " "
        } else {
            ""
        };
        self.inputs.record(&format!("{blank}{}", submission.text));
        self.send(submission, mode);
    }

    /// A message from the command line, as if it had been typed and Enter pressed. When it can't be sent it stays in the
    /// input box
    fn type_and_send(&mut self, message: &str) {
        self.splash.skip();
        self.input.paste(message);
        if let Some(submission) = self.input.submit() {
            self.submit(submission, WaitMode::Steer);
        }
    }

    /// What the command line wants from the thread that is open now. Without `send`, or on another model than the one that
    /// was asked for, the message is only put into the input box
    fn begin(&mut self, first: First, send: bool) {
        let mut switched = Ok(());
        if first.model.is_some() || first.effort.is_some() {
            switched = self.use_model(first.model, first.effort);
        }
        if let Some(message) = first.message {
            match send && switched.is_ok() {
                true => self.type_and_send(&message),
                false => self.input.paste(&message),
            }
        }
        if let Err(e) = switched {
            self.toast.show(ToastKind::Error, e);
        }
    }

    /// `-m` and `--effort`: a switch for this thread that isn't saved
    fn use_model(&mut self, model: Option<String>, effort: Option<String>) -> Result<(), String> {
        let model = model.unwrap_or_else(|| self.model.name());
        let same_effort = effort.is_none() || effort.as_deref() == self.model.effort;
        // A thread's record of its models has only real switches
        if model == self.model.name() && same_effort {
            return Ok(());
        }
        let command = Command::SetModel {
            model: model.clone(),
            effort,
            save: false,
        };
        let failed = |e: CommandError| format!("Couldn't switch to {model}: {}", e.message);
        self.request(command).map(drop).map_err(failed)
    }

    /// Once the page of threads is closed: what is for the chosen one. Without a choice nothing is sent, because nobody
    /// asked for a new thread. Returns whether something happened
    fn begin_after_choice(&mut self) -> bool {
        if self.page.is_some() {
            return false;
        }
        let Some(first) = self.after_choice.take() else {
            return false;
        };
        self.begin(first, self.thread.is_some());
        true
    }

    /// The command popup's rows for the input box as it is now, and whether it's open. Empty = closed: the text
    /// doesn't start with "/", the cursor isn't on the first line, nothing matches, Esc closed it, or the approval
    /// panel or a page is in front of it (it keeps its selection then)
    fn sync_popup(&mut self) -> Vec<Item> {
        if self.is_asking() || self.page.is_some() {
            self.command_popup.hide();
            return Vec::new();
        }
        let line = self.input.command_line().unwrap_or_default();
        let items = commands::completions(line, &self.skills);
        let open = self.command_popup.sync(line, &items);
        if open { items } else { Vec::new() }
    }

    /// Whether the input box's first line is only the command list's filter: the list is open, or a page that goes back
    /// to it. Also while an approval hides them
    fn filtering(&self) -> bool {
        match &self.page {
            Some(open) => open.line.is_some(),
            None => self.input.command_line().is_some_and(|line| {
                !self.command_popup.is_dismissed(line)
                    && !commands::completions(line, &self.skills).is_empty()
            }),
        }
    }

    /// A message comes back into the input box
    fn restore_message(&mut self, submission: Submission) {
        match self.filtering() {
            true => self.input.restore_behind_filter(submission),
            false => self.input.restore(submission),
        }
    }

    /// A key for the open command popup. Returns false when it's closed or the key isn't one of its keys
    fn popup_key(&mut self, key: KeyEvent) -> bool {
        let items = self.sync_popup();
        if items.is_empty() {
            return false;
        }
        let item = &items[self.command_popup.selected()];
        match key.code {
            // Tab and Enter both choose the row; Shift+Enter still inserts a newline
            KeyCode::Tab | KeyCode::Enter if key.modifiers.is_empty() => self.run_item(item),
            // The box is as it was before the "/". Text that came there another way stays
            KeyCode::Esc => {
                if !self.input.cancel_command() {
                    self.command_popup.dismiss();
                }
            }
            _ => return self.command_popup.handle_key(key),
        }
        true
    }

    /// A character went into the input box: maybe into a word that begins with "@"
    fn typed_in_box(&mut self) {
        if !self.filtering() {
            let word = self.input.at_word();
            let root = &self.client.snapshot.workspace_root;
            self.file_popup.typed(word.as_ref(), root, &self.news);
        }
    }

    /// Bring the list of files up to date with the input box. Returns whether it's open. What is in front of the input
    /// box hides it, and it is back afterwards
    fn sync_files(&mut self) -> bool {
        if self.is_asking() || self.page.is_some() || self.quitting.is_some() || self.filtering() {
            self.file_popup.hide();
            return false;
        }
        self.file_popup.sync(self.input.at_word().as_ref())
    }

    /// A key for the open list of files. Returns false when it's closed or the key isn't one of its keys
    fn files_key(&mut self, key: KeyEvent) -> bool {
        if !self.sync_files() {
            return false;
        }
        match key.code {
            KeyCode::Tab | KeyCode::Enter if key.modifiers.is_empty() => self.take_file(),
            KeyCode::Esc => self.file_popup.dismiss(),
            _ => return self.file_popup.handle_key(key),
        }
        true
    }

    /// The highlighted file goes into the message, in place of what was typed for it. A picture is attached, like one
    /// that is pasted. While nothing was found yet this does nothing
    fn take_file(&mut self) {
        let path = self.file_popup.selected().map(|row| row.path.clone());
        let Some((path, word)) = path.zip(self.input.at_word()) else {
            return;
        };
        self.input.take_word(&word);
        if file_popup::is_picture(&path) {
            let root = &self.client.snapshot.workspace_root;
            match attachment::from_file(&root.join(&path)) {
                Ok(image) => return self.attach(image),
                Err(e) => self.toast.show(ToastKind::Error, format!("{e:#}")),
            }
        }
        self.input.insert_word(&file_popup::mention(&path));
    }

    /// Choosing a popup row runs it, whatever is typed: "/con" runs /config. Only the first line is the command's: a
    /// draft on the lines below stays. A command with a page opens it over the popup, which stays as it is
    /// underneath for Esc to go back to. When something is in the way, the popup says so and stays open
    fn run_item(&mut self, item: &Item) {
        self.command_popup.clear_error();
        let parsed = commands::parse(&item.label);
        let command = parsed.map(|(command, _)| command);
        if let Some(why) = self.must_wait(command) {
            return self.command_popup.fail(why.to_string());
        }
        self.inputs.record(&item.label);
        let Some(command) = command else {
            self.input.take_command();
            let submission = Submission {
                text: item.label.clone(),
                images: Vec::new(),
            };
            return self.send(submission, WaitMode::Steer);
        };
        if command.has_page {
            let line = self.input.command_line().map(str::to_string);
            match commands::run(self, command, None, item.label.clone()) {
                Ok(()) => {
                    if let Some(open) = &mut self.page {
                        open.line = line;
                    }
                }
                Err(e) => self.command_popup.fail(e),
            }
            return;
        }
        // The line goes first: /update takes the input box along as it is
        let taken = self.input.take_command();
        if let Err(e) = commands::run(self, command, None, item.label.clone()) {
            self.input.put_back(taken);
            self.command_popup.fail(e);
        }
    }

    /// Enter with a command typed out on the first line, arguments and all, and the popup closed. Only that line is
    /// run; the rest of the box is a draft and stays. Returns false if there's no command there
    fn run_first_line(&mut self) -> bool {
        let Some(line) = self.input.first_line().map(|line| line.trim().to_string()) else {
            return false;
        };
        let Some((command, _)) = commands::parse(&line) else {
            return false;
        };
        // The line stays, to press Enter again afterwards
        if let Some(why) = self.must_wait(Some(command)) {
            self.toast.show(ToastKind::Error, why);
            return true;
        }
        self.input.take_command();
        let submission = Submission {
            text: line,
            images: Vec::new(),
        };
        self.submit(submission, WaitMode::Steer);
        true
    }

    /// Why this command (None: a message or a skill, for the model) can't run now
    fn must_wait(&self, command: Option<&commands::Command>) -> Option<&'static str> {
        match command {
            Some(command) if command.name == commands::UPDATE => self.cannot_update_yet(),
            Some(command) if command.during_reply => None,
            _ if self.own_command.is_some() => Some(user_command::WAIT_FOR_COMMAND),
            Some(command)
                if matches!(command.name, commands::UNDO | commands::REDO) && !self.sending() =>
            {
                self.cannot_undo_yet()
            }
            _ if self.sending() => Some(STILL_SENDING),
            _ if self.running.is_none() => None,
            Some(_) => Some(REPLY_RUNNING),
            None if self.can("waiting") => None,
            None => Some(OLD_PROCESS),
        }
    }

    /// Show a page of the command palette. Esc closes it, unless run_item says what to go back to
    fn open_page(&mut self, page: Page) {
        self.page = Some(OpenPage {
            page,
            line: None,
            below: None,
        });
    }

    /// A click on the model label: /model, whether the command list is open or not
    fn open_models_from_label(&mut self) {
        let listed = !self.sync_popup().is_empty();
        let line = match &self.page {
            Some(open) => open.line.clone(),
            None if listed => self.input.command_line().map(str::to_string),
            None => None,
        };
        let command = commands::parse("/model").map(|(command, _)| command);
        let opened = match self.must_wait(command) {
            Some(why) => Err(why.to_string()),
            None => self.open_models(),
        };
        match (opened, &mut self.page) {
            (Ok(()), Some(open)) => open.line = line,
            (Ok(()), None) => {}
            (Err(e), None) if line.is_some() => self.command_popup.fail(e),
            (Err(e), _) => self.toast.show(ToastKind::Error, e),
        }
    }

    /// What came of a key or the mouse on the open page
    fn act(&mut self, action: PageAction) {
        match action {
            PageAction::None => {}
            PageAction::Close => {
                self.page = self.page.take().and_then(|open| open.below).map(|b| *b);
                self.refresh_soon();
            }
            PageAction::Copy(text) => self.copy(&text),
            PageAction::Stop(id) => self.stop_task(id),
            PageAction::CloseAccess(opening) => {
                let closed = self.close_access(opening);
                self.toast_error(closed);
            }
            PageAction::Sandbox(on) => {
                let switched = self.set_sandbox(on);
                self.toast_error(switched);
            }
            PageAction::Choose(Pick::Task(id)) => self.open_task(id),
            PageAction::Choose(pick) => self.picked(pick),
        }
    }

    fn toast_error(&mut self, result: Result<(), String>) {
        if let Err(e) = result {
            self.toast.show(ToastKind::Error, e);
        }
    }

    /// A row of a page was chosen. When it worked the palette closes: the page, and the command list it came from with
    /// the text typed for it. Otherwise the page says why not and stays
    fn picked(&mut self, pick: Pick) {
        let line = self.page.as_ref().and_then(|open| open.line.clone());
        let result = match pick {
            Pick::Model { name, effort } => self.pick_model(name, effort),
            Pick::Effort(level) => self.confirm_effort(level),
            Pick::Thread(id) => self.resume_thread(id),
            // Not answers that close a page: see act and answer_quit
            Pick::Task(_) | Pick::Quit(_) => return,
        };
        match (result, &mut self.page) {
            (Ok(()), _) => {
                self.page = None;
                if line.is_some() && self.input.first_line() == line.as_deref() {
                    self.input.take_command();
                }
            }
            (Err(e), Some(open)) => open.page.fail(e),
            (Err(e), None) => self.toast.show(ToastKind::Error, e),
        }
    }

    fn on_mouse(&mut self, mouse: MouseEvent) -> io::Result<()> {
        // Like a key, any mouse event ends the splash before it's handled
        self.splash.skip();
        if let Some(question) = &mut self.quitting {
            let action = question.handle_mouse(mouse);
            self.answer_quit(action);
            return self.update_pointer(Position::new(mouse.column, mouse.row));
        }
        // The command palette lies over everything else: over it, the mouse is the palette's, unless a drag that began
        // in the message area or on the input box's border is going on. A click on a row runs it, like Enter
        let items = self.sync_popup();
        let pos = Position::new(mouse.column, mouse.row);
        let over_page = self.shown_page().is_some_and(|page| page.has_mouse(pos));
        self.sync_files();
        let over_list = self.command_popup.contains(pos) || self.file_popup.contains(pos);
        let over_popup = (over_page || over_list)
            && !self.messages.is_dragging()
            && !self.messages.is_selecting()
            && !self.input.is_resizing();
        if let Some(entry) = self.command_popup.handle_mouse(mouse) {
            self.run_item(&items[entry]);
        } else if self.file_popup.handle_mouse(mouse) {
            self.take_file();
        } else if let Some(page) = self.shown_page() {
            let action = page.handle_mouse(mouse);
            self.act(action);
        }
        // What's under the palette sees the mouse off screen, so nothing there reacts and old hovers end
        let mouse = if over_popup {
            MouseEvent {
                column: u16::MAX,
                row: u16::MAX,
                ..mouse
            }
        } else {
            mouse
        };
        // The model label sits in the right corner of the input box's top border: a click opens the model page, like
        // typing /model. While the approval panel is up the label isn't shown, its area is empty and it gets no clicks
        if self.model_label.handle_mouse(mouse) {
            self.open_models_from_label();
        }
        // The update label on the bottom border, like typing /update
        if self.updates.handle_mouse(mouse)
            && let Err(e) = self.update_and_restart()
        {
            self.toast.show(ToastKind::Error, e);
        }
        // The usage meter and the model label sit on the input box's top border. Keep them out of the way while
        // dragging to resize; otherwise they handle their own hover/click before the top-border resize sees the event
        let over_meter = !over_popup
            && !self.input.is_resizing()
            && (self.usage_meter.contains(pos)
                || self.usage_meter.is_pressed()
                || self.model_label.contains(pos)
                || self.model_label.is_pressed());
        if !self.input.is_resizing() {
            self.usage_meter.handle_mouse(mouse);
        }
        // The approval panel covers the input box's place; then the mouse belongs to the panel and the input box ignores it
        let used_by_input = if self.is_asking() {
            let choice = self
                .approval_mut()
                .and_then(|a| a.prompt.handle_mouse(mouse));
            if let Some(choice) = choice {
                self.answer(choice);
            }
            let panel = self.undo.panel.as_mut();
            if let Some(answer) = panel.and_then(|panel| panel.handle_mouse(mouse)) {
                self.answer_undo(answer);
            }
            false
        } else if over_meter {
            self.input.clear_top_hover();
            !matches!(
                mouse.kind,
                MouseEventKind::ScrollUp | MouseEventKind::ScrollDown
            )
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
            MouseResult::OpenAgent(id) => {
                // The question is where a page would be
                if !self.is_asking() {
                    self.open_task(id);
                }
                true
            }
            MouseResult::OpenDiff => {
                if !self.is_asking() {
                    let opened = self.open_diff(false);
                    self.toast_error(opened);
                }
                true
            }
        };

        if !over_popup && !used_by_input && !used_by_messages {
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

        self.update_pointer(pos)
    }

    /// Pick the pointer shape from the mouse position and drag state. Dragging wins, and holds even when the mouse leaves the area
    fn update_pointer(&mut self, pos: Position) -> io::Result<()> {
        // A click may just have run a command and closed the popup: then it has no rows for the hand pointer
        self.sync_popup();
        self.sync_files();
        let approval = self.running.as_ref().and_then(|r| r.approval.as_ref());
        let wanted = if let Some(question) = &self.quitting {
            match question.on_row(pos) {
                true => Pointer::Hand,
                false => Pointer::Arrow,
            }
        } else if self.undo.panel.as_ref().is_some_and(|p| p.on_answer(pos)) {
            Pointer::Hand
        } else if self.is_asking() {
            // While the panel is shown the input box isn't on screen, so ignore its border; the panel gets the normal arrow
            if self.messages.is_dragging()
                || approval.is_some_and(|approval| approval.prompt.contains(pos))
                || self.undo.panel.as_ref().is_some_and(|p| p.contains(pos))
                || self.messages.on_scrollbar(pos)
            {
                Pointer::Arrow
            } else if self.messages.on_toggle(pos) {
                Pointer::Hand
            } else {
                Pointer::Text
            }
        } else if self.input.is_resizing() {
            Pointer::ResizeVertical
        } else if self.messages.is_dragging() {
            Pointer::Arrow
        } else if let Some(open) = self.page.as_ref().filter(|open| open.page.has_mouse(pos)) {
            open.page.pointer(pos)
        } else if self.command_popup.on_row(pos) || self.file_popup.on_row(pos) {
            // The palette's rows can be clicked; the rest of it is a panel
            Pointer::Hand
        } else if self.command_popup.contains(pos) || self.file_popup.contains(pos) {
            Pointer::Arrow
        } else if self.usage_meter.contains(pos) || self.model_label.contains(pos) {
            Pointer::Hand
        } else if self.input.on_top_border(pos) {
            Pointer::ResizeVertical
        } else if self.messages.on_scrollbar(pos) {
            Pointer::Arrow
        } else if self.messages.on_toggle(pos) || self.updates.contains(pos) {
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
        if let Some(question) = &mut self.quitting {
            return question.paste(&text);
        }
        // While a page is open, pasted text goes into its filter
        if let Some(page) = self.shown_page() {
            return page.paste(&text);
        }
        let paths = match self.input.is_shell() {
            true => Vec::new(),
            false => attachment::image_paths(&text),
        };
        if paths.is_empty() {
            match self.filtering() {
                true => self.input.paste_into_filter(&text),
                false => self.input.paste(&text),
            }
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
        if self.input.is_shell() {
            let text = "A command can't have an image";
            return self.toast.show(ToastKind::Error, text);
        }
        let size = format!("{}×{}", image.width, image.height);
        let number = self.input.attach(image);
        self.toast
            .show(ToastKind::Success, format!("Added image {number} ({size})"));
    }

    /// Send a command to the session and wait for its reply, then take in the events it sent meanwhile, so the
    /// screen and the App's state are up to date when this returns. Without a connection it fails at once
    fn request(&mut self, command: Command) -> CommandResult {
        self.try_request(&command)
            .unwrap_or_else(|_| Err(CommandError::new(ErrorCode::Closed, RECONNECTING)))
    }

    /// The same, but without a connection this gives back the reply to wait for: the client sends the command when it
    /// has one again. Dropping the reply calls it off
    fn try_request(&mut self, command: &Command) -> Result<CommandResult, Reply> {
        let mut reply = match self.client.start(command) {
            Ok(reply) => reply,
            Err(e) => return Ok(Err(e)),
        };
        let result = self.runtime.block_on(self.client.wait(&mut reply, ANSWER));
        self.receive_events();
        result.ok_or(reply)
    }

    /// Send a command that has to arrive, now or when the connection is back
    fn deliver(&mut self, command: &Command, sent: Sent) {
        match self.try_request(command) {
            Ok(result) => self.settle(sent, result),
            Err(reply) => self.waiting.push((sent, reply)),
        }
    }

    /// The replies that came late. True if there was one
    fn take_replies(&mut self) -> bool {
        let mut done = Vec::new();
        self.waiting = std::mem::take(&mut self.waiting)
            .into_iter()
            .filter_map(|(sent, mut reply)| match reply.try_take() {
                None => Some((sent, reply)),
                Some(result) => {
                    done.push((sent, result));
                    None
                }
            })
            .collect();
        let any = !done.is_empty();
        for (sent, result) in done {
            self.settle(sent, result);
        }
        any
    }

    fn settle(&mut self, sent: Sent, result: CommandResult) {
        match (sent, result) {
            (Sent::Message(submission), Err(e)) => {
                self.restore_message(submission);
                self.toast.show(ToastKind::Error, e.message);
            }
            (Sent::Take, Ok(Response::Taken { text, images })) => self.taken(text, images),
            // It was sent just now
            (Sent::Take, Err(e)) => self.toast.show(ToastKind::Error, e.message),
            (Sent::Refresh, Ok(response)) => self.on_refresh(response),
            (Sent::Keys, Ok(Response::Models { models })) => self.keys = models,
            // It couldn't be opened for that long. The question stays
            (Sent::Answer { .. }, Err(e)) if e.code == ErrorCode::InvalidParams => {
                self.toast.show(ToastKind::Error, e.message);
            }
            // Already resolved or the turn is over: close the panel anyway
            (
                Sent::Answer {
                    approval_id,
                    call_id,
                    allowed,
                },
                Err(_),
            ) => {
                if let Some(running) = &mut self.running
                    && running.approval.take_if(|a| a.id == approval_id).is_some()
                {
                    self.turn.answered(&mut self.messages, &call_id, allowed);
                }
            }
            (Sent::UndoPreview { again }, result) => self.show_preview(result, again),
            (Sent::Undo, result) => self.took_back(result),
            (Sent::Diff, result) => {
                // Another page is open by now
                if self.page.is_none() {
                    let opened = self.show_diff(result);
                    self.toast_error(opened);
                }
            }
            (Sent::Redo | Sent::UserRan, Err(e)) => self.toast.show(ToastKind::Error, e.message),
            // The effects came as events
            _ => {}
        }
    }

    /// A message is on its way to a session that hasn't taken it yet
    fn sending(&self) -> bool {
        self.waiting
            .iter()
            .any(|(sent, _)| matches!(sent, Sent::Message(_)))
    }

    /// Send a user message: the session checks it, records it and starts the agent. While a reply runs it waits,
    /// `mode` says for what
    fn send(&mut self, submission: Submission, mode: WaitMode) {
        // Local commands stay out of the conversation sent to the model. They run from the same table the command
        // popup lists, so the two can't drift apart
        let parsed = match submission.images.is_empty() {
            true => commands::parse(&submission.text),
            false => None,
        };
        // It can't be sent now: put the text and images back in the input box so nothing is lost
        if let Some(why) = self.must_wait(parsed.map(|(command, _)| command)) {
            self.input.restore(submission);
            self.toast.show(ToastKind::Error, why);
            return;
        }
        if let Some((command, args)) = parsed {
            if let Err(e) = commands::run(self, command, args, submission.text.clone()) {
                self.toast.show(ToastKind::Error, e);
            }
            return;
        }
        let Submission { text, images } = submission;

        // The session refuses images a text-only model can't see, and expands a /skill invocation. It echoes the
        // message as the screen shows it (images as labels) in its user_message event
        let send = TurnSend {
            // If the connection breaks now, the client sends it again, and the session knows it by this
            client_msg_id: Some(uuid::Uuid::now_v7().to_string()),
            text: text.clone(),
            images: images
                .iter()
                .map(|image| ImageIn {
                    mime: image.mime.to_string(),
                    data: image.data.clone(),
                    width: image.width,
                    height: image.height,
                })
                .collect(),
            ..TurnSend::text("")
        };
        let submission = Submission { text, images };
        // Also when nothing seems to run: a finished task may have started a reply just now
        let command = match mode {
            _ if !self.can("waiting") => Command::TurnSend(send),
            WaitMode::Steer => Command::TurnSteer(send),
            WaitMode::Queue => Command::TurnQueue(send),
        };
        self.deliver(&command, Sent::Message(submission));
    }

    /// Levels offered by the /effort page, in cycling order.
    fn effort_levels(&self) -> &'static [&'static str] {
        self.model.efforts
    }

    /// Set the current model's effort, and save it for the next start
    fn confirm_effort(&mut self, level: &'static str) -> Result<(), String> {
        let command = Command::SetModel {
            model: self.model.name(),
            effort: Some(level.to_string()),
            save: true,
        };
        if let Response::ModelSet(set) = self.request(command).map_err(|e| e.message)? {
            self.toast
                .show(ToastKind::Success, format!("Effort: {level}"));
            self.saved(set.save_error);
        }
        Ok(())
    }

    /// The session saves the model and effort in use to the config file, for the next start. A failure only costs
    /// the next start its default, so it's a toast, over the one saying what changed
    fn saved(&mut self, error: Option<String>) {
        if let Some(e) = error {
            self.toast
                .show(ToastKind::Error, format!("Couldn't save the choice: {e}"));
        }
    }

    /// /compact. What becomes of it arrives as events
    fn compact(&mut self, focus: Option<&str>) -> Result<(), String> {
        if !self.can("compact") {
            return Err(OLD_CANT_COMPACT.to_string());
        }
        let focus = focus.map(str::to_string);
        let request = self.request(Command::ThreadCompact { focus });
        request.map(|_| ()).map_err(|e| e.message)
    }

    /// Open the model page (/model, or a click on the model label)
    fn open_models(&mut self) -> Result<(), String> {
        let rows = match self.request(Command::ModelsList) {
            Ok(Response::Models { models }) => models,
            Ok(_) => return Ok(()),
            Err(e) => return Err(e.message),
        };
        let current = rows.iter().position(|row| self.model.is(&row.model));
        let rows = rows
            .into_iter()
            .map(|row| ModelRow {
                effort: row.model.effort.as_deref().map(intern),
                efforts: intern_levels(&row.model.efforts),
                provider: row.model.provider,
                id: row.model.id,
                vision: row.model.vision,
                key: page_key(row.key),
            })
            .collect();
        self.open_page(Page::Picker(Picker::models(rows, current)));
        Ok(())
    }

    /// Switch to the model chosen on its page (`name` is provider/id), if it's another one.
    /// No message goes into the conversation; the label and header show the new model, and a toast says so
    fn pick_model(&mut self, name: String, effort: Option<&'static str>) -> Result<(), String> {
        if self.model.name() == name && effort == self.model.effort {
            return Ok(());
        }
        let command = Command::SetModel {
            model: name,
            effort: effort.map(str::to_string),
            save: true,
        };
        let Response::ModelSet(set) = self.request(command).map_err(|e| e.message)? else {
            return Ok(());
        };
        // Say it now if there's no key, rather than when the first request fails
        let key = match page_key(set.key) {
            KeyStatus::Found => "",
            KeyStatus::AntLogin => " (no key: will try ant login)",
            KeyStatus::Missing => " (no key)",
        };
        let suffix = effort
            .map(|level| format!(" · {level}"))
            .unwrap_or_default();
        self.toast.show(
            ToastKind::Success,
            format!(
                "Switched to {}/{}{suffix}{key}",
                set.model.provider, set.model.id
            ),
        );
        self.saved(set.save_error);
        Ok(())
    }

    /// /model provider/id: switch to that model and carry on with the same conversation
    fn switch_model(&mut self, name: &str) {
        let command = Command::SetModel {
            model: name.to_string(),
            effort: None,
            save: true,
        };
        let reply = match self.request(command) {
            Ok(Response::ModelSet(set)) => {
                self.saved(set.save_error);
                format!("Switched to `{name}`")
            }
            Ok(_) => return,
            Err(e) if e.code == ErrorCode::UnknownModel => {
                format!("⚠ No model named `{name}`; type /model to choose one")
            }
            Err(e) => format!("⚠ {}", e.message),
        };
        self.messages.push_local(Role::Assistant, reply);
    }

    /// The page of /config, /skills or /mcp: the session's view, which is the one in effect
    fn open_info(&mut self, title: &'static str, topic: Topic) -> Result<(), String> {
        match self.request(Command::InfoGet { topic }) {
            Ok(Response::Info { markdown }) => {
                self.open_page(Page::Text(TextPage::new(title, markdown)));
                Ok(())
            }
            Ok(_) => Ok(()),
            Err(e) => Err(e.message),
        }
    }

    /// Take in what the client has for us: the session's events, changes of the connection, late replies. Doesn't
    /// block. Returns true if anything arrived
    fn receive_events(&mut self) -> bool {
        let mut received = false;
        while let Ok(update) = self.client.updates.try_recv() {
            received = true;
            match update {
                Update::Event(envelope) => self.on_event(envelope),
                Update::Reconnecting => {
                    self.link = LinkState::Reconnecting {
                        since: Instant::now(),
                        wanted: self.link == LinkState::Down,
                    }
                }
                Update::Restored(restored) => self.on_restored(*restored),
                Update::Down(down) => self.on_down(down),
            }
        }
        self.take_replies() || received
    }

    /// The connection is back. The screen stays; the events it missed come next
    fn on_restored(&mut self, restored: Restored) {
        let Restored {
            snapshot,
            capabilities,
            respawned,
            reset,
            ..
        } = restored;
        self.capabilities = capabilities;
        if !reset {
            self.show_waiting(snapshot.queue.clone(), snapshot.tasks.clone());
            self.usage_meter.context = snapshot.context;
            // The new process has read the config again
            for warning in &snapshot.warnings {
                if !self.warned.contains(warning) {
                    self.warn(warning.clone());
                }
            }
        }
        let wanted = matches!(self.link, LinkState::Reconnecting { wanted: true, .. });
        self.link = LinkState::Up;
        if reset {
            self.show(snapshot);
        } else if self.thread.is_some() || !respawned {
            self.model = CurrentModel::new(&snapshot.model);
        } else if !self.model.is(&snapshot.model)
            || self.model.effort != snapshot.model.effort.as_deref()
        {
            // Nothing was said yet, so the new process doesn't know what was chosen here
            let command = Command::SetModel {
                model: self.model.name(),
                effort: self.model.effort.map(str::to_string),
                save: false,
            };
            if let Ok(reply) = self.client.start(&command) {
                self.waiting.push((Sent::Model, reply));
            }
        }
        if respawned && !wanted && self.thread.is_some() {
            let home = crate::paths::Home::from_env();
            let log = home
                .as_ref()
                .map(|home| tilde(&home.daemon_log(), home_dir().as_deref()))
                .unwrap_or_default();
            let mut text = format!(
                "⚠ capy's background process for this thread stopped unexpectedly and was started again (see {log})"
            );
            if let Some(way_back) = home.and_then(|home| crate::update::way_back(home.root())) {
                text += &format!("\n{way_back}");
            }
            self.messages.push_local(Role::Assistant, text);
        }
    }

    /// There is no connection, and the client isn't trying to get one
    fn on_down(&mut self, down: Down) {
        let retried = matches!(self.link, LinkState::Reconnecting { wanted: true, .. });
        self.link = LinkState::Down;
        if self.running.take().is_some() {
            self.turn.done(&mut self.messages);
            // Somebody ended its process: that is known
            let how = match &down {
                Down::Stopped(_) => How::Cancelled,
                Down::Failed(_) | Down::Gone => How::Failed,
            };
            self.attention.ended(how, Instant::now());
        }
        let what = match &down {
            Down::Stopped(_) => "The process running this thread has ended",
            Down::Failed(problem) if retried => {
                // The first time left a line in the message area
                return self.toast.show(ToastKind::Error, problem.clone());
            }
            Down::Failed(problem) => problem,
            Down::Gone => {
                "The process running this thread is gone, and the conversation was not saved"
            }
        };
        let next = match self.thread {
            _ if down != Down::Gone && self.client.is_remote() => {
                "Send a message to start it again".to_string()
            }
            Some((id, true)) => format!("To go on: /new, or quit and run capy -r {}", id.short()),
            _ => "Type /new to start over".to_string(),
        };
        self.messages
            .push_local(Role::Assistant, format!("⚠ {what}. {next}"));
    }

    /// One event from the session, live or replayed. The display of a turn is left to TurnView
    fn on_event(&mut self, envelope: Envelope) {
        use session::Event;
        // A resumed thread's events up to the snapshot: its totals and model are already in the snapshot
        let replayed = envelope
            .seq
            .zip(self.replayed_until)
            .is_some_and(|(seq, until)| seq <= until);
        let messages = &mut self.messages;
        match envelope.event {
            Event::ThreadStarted { id, saved } => self.thread_is(Some((id, saved))),
            Event::Usage { .. } | Event::ModelChanged { .. } if replayed => {}
            Event::TurnStarted { turn, kind, .. } => {
                self.undo.turn_started(turn, messages);
                self.running = Some(RunningTurn {
                    compact: kind == Some(TurnKind::Compact),
                    approval: None,
                })
            }
            Event::CompactionStarted { .. } => self.turn.compaction_started(),
            Event::Compacted {
                trigger,
                focus,
                summary,
                tokens_before,
                tokens_after,
            } => {
                let tokens = (tokens_before, tokens_after);
                self.turn
                    .compacted(messages, trigger, focus, summary, tokens);
            }
            Event::UserCommand(command) => user_command::show(messages, &command),
            // Not from the user: it tells the model what the lines about the ended tasks said
            Event::UserMessage { tasks, .. } if !tasks.is_empty() => {}
            Event::UserMessage {
                from_capy: true, ..
            } => {}
            // turns_undone, right behind it, says it
            Event::UserMessage { note: true, .. } => {}
            Event::TurnsUndone { turn, shown, did } => {
                let line = undo::undone_line(&shown, &did);
                self.undo.undone(envelope.seq, turn, line, messages);
                self.turn = TurnView::default();
                if !replayed {
                    // The session says what is left, if anything is
                    self.usage_meter.context = None;
                }
            }
            Event::TurnsRedone { undone, shown, did } => self.on_redone(undone, &shown, &did),
            Event::UserMessage { shown, .. } => {
                messages.push(Role::User, shown);
            }
            Event::RequestStarted { .. } => self.turn.request_start(),
            Event::Retry { retry } => self.turn.retry(retry),
            Event::ThinkingStarted => self.turn.thinking(),
            Event::TextDelta { text } => self.turn.text_delta(messages, text),
            Event::ToolCallStarted { name } => self.turn.tool_call_start(messages, name),
            Event::Reply {
                text,
                stop,
                tool_calls,
            } => {
                let stop = session::parse_stop(&stop);
                self.turn.reply(messages, &text, &stop, &tool_calls);
                let root = &self.client.snapshot.workspace_root;
                for call in &tool_calls {
                    if matches!(&*call.name, "read_file" | "edit_file" | "write_file")
                        && let Some(path) = call.arguments["path"].as_str()
                    {
                        self.file_popup.used(path, root);
                    }
                }
            }
            Event::ApprovalRequested(approval) => self.ask(approval),
            Event::ToolStarted { call_id } => self.turn.tool_started(call_id, Duration::ZERO),
            Event::ApprovalResolved {
                approval_id,
                call_id,
                allowed,
                ..
            } => {
                self.turn.answered(messages, &call_id, allowed);
                if let Some(running) = &mut self.running {
                    running.approval.take_if(|a| a.id == approval_id);
                }
            }
            Event::ToolResult {
                call_id,
                summary,
                detail,
                ..
            } => self.turn.tool_result(messages, &call_id, summary, detail),
            Event::Usage {
                model,
                id,
                usage,
                web_requests,
                price,
                agent,
            } => {
                let model = UsageModel {
                    name: model,
                    id,
                    price,
                };
                if agent.is_some() {
                    record_usage(&mut self.agents_usage, model.clone(), usage);
                }
                record_usage(&mut self.usage, model, usage);
                self.usage_meter.web_requests += web_requests;
            }
            Event::TurnEnded {
                outcome,
                error,
                reason,
                changes,
                ..
            } => {
                let how = match outcome {
                    Outcome::Completed => How::Done,
                    Outcome::Cancelled => How::Cancelled,
                    Outcome::Failed | Outcome::Interrupted => How::Failed,
                };
                if !replayed {
                    self.attention.ended(how, Instant::now());
                }
                let compact = self.running.as_ref().is_some_and(|running| running.compact);
                match outcome {
                    Outcome::Completed if compact => self.turn.done(messages),
                    _ if compact => {
                        let why = error.unwrap_or_default();
                        self.turn.not_compacted(messages, outcome, &why);
                    }
                    Outcome::Cancelled => {
                        self.turn.cancel(messages);
                        // They cost money, and nothing else says that Esc wasn't for them
                        if !replayed && self.tasks.iter().any(|task| task.agent.is_some()) {
                            let running = tasks::running(&self.tasks);
                            let text = format!("Stopped. {running} still running · /tasks");
                            self.toast.show(ToastKind::Success, text);
                        }
                    }
                    Outcome::Interrupted => {
                        self.turn.interrupted(messages);
                        // Just now, not somewhere in the history. Not part of the thread
                        if !replayed {
                            let next = "Send a message (for example “continue”) to pick it up";
                            messages.push_local(Role::Assistant, next.to_string());
                        }
                    }
                    _ => {
                        if let Some(error) = error {
                            self.turn.error(messages, &error, reason);
                        }
                        self.turn.done(messages);
                    }
                }
                if let Some(changes) = changes {
                    messages.push_changes(*changes);
                }
                self.running = None;
            }
            Event::ModelChanged { model } => self.model = CurrentModel::new(&model),
            Event::Context(context) => self.usage_meter.context = Some(context),
            Event::SandboxChanged { sandbox } => self.sandbox_changed(sandbox),
            Event::Synced { turn: None } => {
                if self.running.take().is_some() {
                    self.turn.done(messages);
                }
            }
            Event::Synced { turn: Some(turn) } => {
                let running = self.running.get_or_insert_default();
                self.turn.catch_up(messages, &turn);
                // After a reconnect the panel may still be up, with the user's choice in it
                let asked = running.approval.as_ref().map(|a| a.id);
                if asked != turn.pending_approval.as_ref().map(|a| a.approval_id) {
                    running.approval = None;
                    if let Some(approval) = turn.pending_approval {
                        self.ask(approval);
                    }
                }
            }
            Event::QueueChanged { messages } => self.queue = messages,
            Event::TaskStarted { task } => {
                self.undo.task_started(task.id);
                if task.agent.is_some() {
                    let (id, title) = (task.id, &task.command);
                    self.turn.agent_started(messages, &task.call_id, id, title);
                    messages.update_agent(id, title, &tasks::agent_state(&task, false));
                }
                // The snapshot knows better what still runs, and so does a client that was away
                if !replayed && self.tasks.iter().all(|known| known.id != task.id) {
                    self.tasks.push(task);
                }
                self.refresh_soon();
            }
            Event::TaskProgress { task } => {
                if let Some(known) = self.tasks.iter_mut().find(|known| known.id == task.id) {
                    *known = task;
                }
            }
            Event::TaskEnded { task } => {
                self.tasks.retain(|known| known.id != task.id);
                self.stopping.retain(|&id| id != task.id);
                messages.update_agent(task.id, &task.command, &tasks::agent_state(&task, false));
                messages.push_notice(task.id, tasks::notice(&task));
                if self.tasks.is_empty() {
                    self.quitting = None;
                }
                self.refresh_soon();
            }
            // The client turns it into a change of the connection
            Event::Closing { .. } => {}
            Event::Notice { level, show, text } => match show {
                Show::Toast => {
                    let kind = match level {
                        Level::Info => ToastKind::Success,
                        Level::Warn | Level::Error => ToastKind::Error,
                    };
                    self.toast.show(kind, text);
                }
                Show::Message => {
                    let role = match level {
                        Level::Info => Role::Assistant,
                        Level::Warn => Role::Warning,
                        Level::Error => Role::Error,
                    };
                    messages.push(role, text);
                }
            },
        }
    }

    /// A tool call needs approval: show the panel
    fn ask(&mut self, approval: ApprovalInfo) {
        self.turn
            .ask_approval(&mut self.messages, &approval.call_id);
        if let Some(running) = &mut self.running {
            running.approval = Some(Approval {
                id: approval.approval_id,
                call_id: approval.call_id.clone(),
                prompt: ApprovalPrompt::new(approval),
            });
        }
    }

    /// The open page, unless an approval is in front of it
    fn shown_page(&mut self) -> Option<&mut Page> {
        if self.is_asking() {
            return None;
        }
        self.page.as_mut().map(|open| &mut open.page)
    }

    /// A question is in the place of the input box: the session waits for the user's approval, or `/undo` asks
    fn is_asking(&self) -> bool {
        let running = self.running.as_ref();
        self.undo.panel.is_some() || running.is_some_and(|running| running.approval.is_some())
    }

    fn approval_mut(&mut self) -> Option<&mut Approval> {
        self.running.as_mut()?.approval.as_mut()
    }

    /// The user made a choice: tell the session, which resolves the approval and closes the panel
    fn answer(&mut self, choice: Choice) {
        let allowed = choice.allowed();
        let Some(approval) = self.approval_mut() else {
            return;
        };
        let (approval_id, call_id) = (approval.id, approval.call_id.clone());
        // Given already, and still on its way
        let given = |(sent, _): &(Sent, Reply)| matches!(sent, Sent::Answer { .. });
        if self.waiting.iter().any(given) {
            return;
        }
        let command = Command::ApprovalAnswer {
            approval_id,
            allow: allowed,
            scope: choice.scope(),
        };
        let sent = Sent::Answer {
            approval_id,
            call_id,
            allowed,
        };
        self.deliver(&command, sent);
    }

    /// Cancel the running turn. The session stops the agent, counts any usage already reported and gives
    /// unfinished calls their "cancelled" results; its turn_ended marks them on screen
    fn cancel(&mut self) {
        let given = |(sent, _): &(Sent, Reply)| matches!(sent, Sent::Cancel);
        if self.running.is_none() || self.waiting.iter().any(given) {
            return;
        }
        self.deliver(&Command::TurnCancel, Sent::Cancel);
    }

    // &mut self: the message area fixes its own scroll position while drawing
    fn render(&mut self, frame: &mut Frame) {
        // At the bottom is the input box, or the approval panel while waiting for approval. The height follows the content, but the message area keeps at least 3 rows
        let screen = frame.area();
        // While the command palette is open, the input box shows nothing: a draft is back when it closes
        let filtering = self.filtering();
        let open = filtering || self.page.is_some() || self.quitting.is_some();
        self.input.cover(open && palette::fits(screen), filtering);
        let max_height = screen.height.saturating_sub(3);
        let approval = self.running.as_ref().and_then(|r| r.approval.as_ref());
        let bottom_height = match (approval, &mut self.undo.panel) {
            (Some(approval), _) => approval.prompt.height(screen.width).min(max_height),
            (_, Some(panel)) => panel.height(screen.width, max_height).min(max_height),
            _ => self.input.height(screen.width, max_height),
        };
        // What waits is listed above the input box, as far as there is room
        let queue_height = match self.is_asking() {
            true => 0,
            false => waiting::height(&self.queue).min(max_height - bottom_height),
        };
        self.drawn_retry = self.turn.retry_shown().filter(|_| !self.is_asking());
        let retry_height = u16::from(self.drawn_retry.is_some())
            .min(max_height.saturating_sub(bottom_height + queue_height));
        let [messages_area, retry_area, queue_area, bottom_area] = Layout::vertical([
            Constraint::Fill(1),
            Constraint::Length(retry_height),
            Constraint::Length(queue_height),
            Constraint::Length(bottom_height),
        ])
        .areas(screen);
        // Too short to show the whole header above the input box: don't animate a picture that can't be seen,
        // show the finished header straight away and let the message area show what fits
        if self.splash.is_playing() && messages_area.height < header::height(messages_area.width) {
            self.splash.skip();
            self.update_header();
        }

        frame.render_widget(&mut self.messages, messages_area);
        // Lined up with the text in the input box
        let retry_area = retry_area.inner(Margin::new(2, 0));
        if let Some(retry) = &self.drawn_retry {
            frame.render_widget(retry.line(retry_area.width.into()), retry_area);
        }
        let queue_area = queue_area.inner(Margin::new(2, 0));
        let lines = waiting::lines(
            &self.queue,
            queue_area.width.into(),
            queue_area.height.into(),
        );
        frame.render_widget(Text::from(lines), queue_area);
        // While the approval panel is up the model label isn't on screen; clear its area so an invisible label can't be
        // hovered or clicked. The same goes for an open page: it is back once the approval is answered
        if self.is_asking() {
            if let Some(open) = &mut self.page {
                open.page.hide();
            }
            self.model_label.hide();
            self.updates.hide();
            self.usage_meter.hide();
        }
        // With the approval panel or a page up, the popup isn't drawn: this also forgets where it was, for the mouse
        self.sync_popup();
        let files = self.sync_files();
        if let Some(approval) = self.approval_mut() {
            // No cursor during approval: typing doesn't go into the input box then
            frame.render_widget(&mut approval.prompt, bottom_area);
        } else if let Some(panel) = &mut self.undo.panel {
            frame.render_widget(panel, bottom_area);
        } else {
            let placeholder = match self.running {
                Some(_) if self.can("waiting") => "Type a message while it works",
                _ => "Ask anything, or type / for commands",
            };
            self.input.set_placeholder(placeholder);
            frame.render_widget(&mut self.input, bottom_area);
            // The bottom border: an update on the left, the project and its branch on the right. 2 cells in from each
            // side to stay clear of the rounded corners
            let border = Rect::new(
                bottom_area.x + 2,
                bottom_area.bottom().saturating_sub(1),
                bottom_area.width.saturating_sub(4),
                1,
            );
            // The update label's first cell is the border before it
            let left = Rect {
                x: border.x.saturating_sub(1),
                width: border.width + 1,
                ..border
            };
            self.updates.render(left, frame.buffer_mut());
            // It takes its text and a cell of the border after it
            let used = Some(self.updates.width()).filter(|&w| w <= left.width);
            let used = used.unwrap_or(0).min(border.width);
            let rest = Rect::new(border.x + used, border.y, border.width - used, 1);
            self.workspace.render(rest, frame.buffer_mut());
            // What the turn does and for how long sits on the left of the top border
            let top_border = Rect::new(
                bottom_area.x + 2,
                bottom_area.y,
                bottom_area.width.saturating_sub(4),
                1,
            );
            self.drawn_status = self.status();
            // That there is no sandbox is always said: before anything else that is on this border
            let no_sandbox = self.has_no_sandbox();
            let warning = no_sandbox.then_some(sandbox::NONE.len() as u16 + 1);
            let warning = warning
                .filter(|&width| width <= top_border.width)
                .unwrap_or(0);
            let has_room = |status: &Status| {
                let title = status_title(status.clone());
                title.width() as u16 + 1 + warning <= top_border.width
            };
            let status = self.drawn_status.clone();
            let rest = if let Some(status) = status.filter(|s| warning == 0 || has_room(s)) {
                let title = status_title(status);
                let used = (title.width() as u16).saturating_add(1);
                frame.render_widget(title, top_border);
                Rect::new(
                    top_border.x.saturating_add(used),
                    top_border.y,
                    top_border.width.saturating_sub(used),
                    1,
                )
            } else {
                top_border
            };
            let rest = Rect::new(rest.x + warning, rest.y, rest.width - warning, 1);
            // The model in the right corner, clear of the status
            let model = ModelName {
                id: &self.model.id,
                effort: self.model.effort,
            };
            let used = match self.model_label.render(&model, rest, frame.buffer_mut()) {
                0 => 0,
                // A cell of the border between it and the cost
                used => used + 1,
            };
            let meter_border = Rect {
                width: rest.width.saturating_sub(used),
                ..rest
            };
            let right = meter_border.right();
            // The session's cost left of the model
            let usage_names = usage_display_names(&self.usage);
            let usage_rows = usage_rows_of(&self.usage, &usage_names);
            let agent_names = usage_display_names(&self.agents_usage);
            let agent_rows = usage_rows_of(&self.agents_usage, &agent_names);
            // The background tasks go left of it: as long as that leaves them any room, both are there
            self.drawn_task_time = self.task_time();
            let labels = tasks::labels(&self.tasks);
            let fits = |room: u16| labels.iter().find(|l| l.width() <= room.into());
            let both = self.usage_meter.width(&usage_rows).and_then(|meter| {
                let beside = meter_border.width.checked_sub(meter + 1)?;
                fits(beside).map(|label| (label, meter))
            });
            let (label, meter_border) = match (both, fits(meter_border.width)) {
                (Some((label, meter)), _) => {
                    let x = meter_border.right() - meter;
                    let meter_border = Rect {
                        x,
                        width: meter,
                        ..meter_border
                    };
                    (Some((label, meter + 1)), meter_border)
                }
                // The tasks matter more
                (_, Some(label)) => (Some((label, 0)), Rect::ZERO),
                _ => (None, meter_border),
            };
            if warning > 0 {
                // Left of whatever is there
                let left = match (&label, self.usage_meter.width(&usage_rows)) {
                    (Some((label, after)), _) => right - after - label.width() as u16,
                    (None, Some(meter)) if meter <= meter_border.width => right - meter,
                    _ => right,
                };
                let gap = u16::from(left < top_border.right());
                let x = left.saturating_sub(warning - 1 + gap).max(top_border.x);
                let style = Style::new().fg(WARNING).bold();
                let buf = frame.buffer_mut();
                buf.set_stringn(
                    x,
                    top_border.y,
                    sandbox::NONE,
                    usize::from(warning - 1),
                    style,
                );
            }
            if let Some((label, after)) = label {
                let area = Rect {
                    x: right - after - label.width() as u16,
                    width: label.width() as u16,
                    ..top_border
                };
                let label = Line::styled(label.clone(), Style::new().fg(ACCENT).bold());
                frame.render_widget(label, area);
            }
            self.usage_meter
                .render(&usage_rows, meter_border, frame.buffer_mut());
            // The command palette goes over everything drawn so far: an open page, or else the command list
            let items = self.sync_popup();
            let place = Place {
                // As many as "/" alone lists: the palette keeps its size while typing narrows the list
                total: commands::completions("/", &self.skills).len(),
                above_input: bottom_area.y - screen.y,
                screen,
            };
            let buf = frame.buffer_mut();
            let cursor = if let Some(open) = &mut self.page {
                let esc = match (&open.line, &open.below) {
                    (None, None) => "close",
                    _ => "back",
                };
                // A text page has none: typing goes nowhere then
                open.page.render(place, esc, buf)
            } else {
                // While hovering the usage meter, show its breakdown card above the input box unless the palette is open (it wins)
                if items.is_empty() && !files {
                    self.usage_meter.render_tooltip(
                        &usage_rows,
                        &agent_rows,
                        screen,
                        bottom_area.y,
                        buf,
                    );
                }
                let column = self.input.cursor_column();
                let list = match files {
                    true => self.file_popup.render(place, buf),
                    false => self.command_popup.render(&items, column, place, buf),
                };
                list.or_else(|| self.input.cursor_position(bottom_area))
            };
            // The real cursor can only be set through Frame: the palette or the input box computes the position, and
            // it's placed here
            if let Some(pos) = cursor {
                frame.set_cursor_position(pos);
            }
        }
        if let Some(question) = &mut self.quitting {
            let place = Place {
                total: 2,
                above_input: bottom_area.y - screen.y,
                screen,
            };
            if let Some(pos) = question.render(place, "stay", frame.buffer_mut()) {
                frame.set_cursor_position(pos);
            }
        }
        // Notifications are drawn last, on top of everything
        frame.render_widget(&mut self.toast, screen);
    }
}

/// Draw a frame wrapped in "synchronized update" markers (ESC [ ? 2026 h / l).
/// After the start marker the terminal holds off refreshing the screen until the end marker, then shows the whole frame at once.
/// Without it the terminal may refresh halfway through a frame, with the cursor still where the message area was being written, so it jumps and flickers.
/// Terminals that don't support it ignore both sequences
fn draw(terminal: &mut screen::Terminal, render: impl FnOnce(&mut Frame)) -> io::Result<()> {
    queue!(terminal.backend_mut(), BeginSynchronizedUpdate)?;
    let result = terminal.draw(render).map(|_| ());
    queue!(terminal.backend_mut(), EndSynchronizedUpdate)?;
    io::Write::flush(terminal.backend_mut())?;
    result
}

/// The session's key status as the model page shows it
fn page_key(key: session::KeyStatus) -> KeyStatus {
    match key {
        session::KeyStatus::Found => KeyStatus::Found,
        session::KeyStatus::AntLogin => KeyStatus::AntLogin,
        session::KeyStatus::Missing => KeyStatus::Missing,
    }
}

/// Effort levels arrive from the session as strings, while the label and the pages keep `&'static str`.
/// The vocabulary is a handful of words, so each distinct one is leaked once
fn intern(level: &str) -> &'static str {
    static SEEN: LazyLock<Mutex<HashSet<&'static str>>> = LazyLock::new(Mutex::default);
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&known) = seen.get(level) {
        return known;
    }
    let leaked: &'static str = Box::leak(level.to_string().into_boxed_str());
    seen.insert(leaked);
    leaked
}

/// The same for a model's list of levels; models share a few lists
fn intern_levels(levels: &[String]) -> &'static [&'static str] {
    type Lists = HashMap<Vec<String>, &'static [&'static str]>;
    static SEEN: LazyLock<Mutex<Lists>> = LazyLock::new(Mutex::default);
    let mut seen = SEEN.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(&known) = seen.get(levels) {
        return known;
    }
    let list: Vec<&'static str> = levels.iter().map(|level| intern(level)).collect();
    let leaked: &'static [&'static str] = Box::leak(list.into_boxed_slice());
    seen.insert(levels.to_vec(), leaked);
    leaked
}

/// The markdown rendering demo, shown when you send /md
const MARKDOWN_DEMO: &str = include_str!("ui/demo.md");

/// What the turn does and for how long; Esc stops it
fn status_title(status: Status) -> Line<'static> {
    let cancel = |seconds: u64| format!(" {seconds}s · esc to cancel ");
    let (word, rest) = match status {
        Status::Reconnecting => ("reconnecting…".to_string(), " ".to_string()),
        Status::Command(seconds) => ("running".to_string(), cancel(seconds)),
        Status::Compacting(seconds) => ("compacting".to_string(), cancel(seconds)),
        Status::Phase(phase, seconds) => {
            let word = match phase {
                Phase::Waiting => "waiting".to_string(),
                Phase::Thinking => "thinking".to_string(),
                Phase::Writing => "writing".to_string(),
                Phase::Calling(tool) => format!("calling {tool}"),
                Phase::Running(tool) => format!("running {tool}"),
            };
            (word, cancel(seconds))
        }
    };
    Line::from(vec![
        Span::styled(" ✻ ", Style::new().fg(ACCENT)),
        Span::styled(word, Style::new().fg(ACCENT).italic()),
        Span::styled(rest, Style::new().fg(MUTED)),
    ])
}

/// Accumulate a usage delta into the per-model table, keeping order of first use
fn record_usage(totals: &mut Vec<(UsageModel, Usage)>, model: UsageModel, delta: Usage) {
    if delta.is_empty() {
        return;
    }
    if let Some((_, usage)) = totals
        .iter_mut()
        .find(|(existing, _)| existing.name == model.name)
    {
        usage.add(delta);
    } else {
        totals.push((model, delta));
    }
}

fn usage_rows_of<'a>(totals: &[(UsageModel, Usage)], names: &'a [String]) -> Vec<ModelUsage<'a>> {
    let rows = totals.iter().zip(names);
    rows.map(|((model, usage), name)| ModelUsage {
        name,
        usage: *usage,
        price: model.price,
    })
    .collect()
}

/// Short model names for the usage tooltip: use the model id unless two used models share an id
fn usage_display_names(totals: &[(UsageModel, Usage)]) -> Vec<String> {
    totals
        .iter()
        .map(|(model, _)| {
            let duplicate_id = totals
                .iter()
                .filter(|(other, _)| other.id == model.id)
                .count()
                > 1;
            if duplicate_id {
                model.name.clone()
            } else {
                model.id.clone()
            }
        })
        .collect()
}

#[cfg(test)]
#[path = "ui/agent_tests.rs"]
mod agent_tests;
#[cfg(test)]
#[path = "ui/attention_tests.rs"]
mod attention_tests;
#[cfg(test)]
#[path = "ui/background_tests.rs"]
mod background_tests;
#[cfg(test)]
#[path = "ui/compaction_tests.rs"]
mod compaction_tests;
#[cfg(test)]
#[path = "ui/daemon_tests.rs"]
mod daemon_tests;
#[cfg(test)]
#[path = "ui/file_tests.rs"]
mod file_tests;
#[cfg(test)]
#[path = "ui/retry_tests.rs"]
mod retry_tests;
#[cfg(test)]
#[path = "ui/sandbox_tests.rs"]
mod sandbox_tests;
#[cfg(test)]
#[path = "ui/undo_tests.rs"]
mod undo_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AgentEvent;
    use crate::llm::{Message, StreamEvent, UserContent};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::MouseButton;
    use tokio::sync::mpsc::UnboundedSender;
    use tokio::sync::oneshot;
    use usage_meter::UsageView;

    /// Drive the UI through the agent's channel without making model requests or running tools:
    /// the session starts a turn whose agent events come from the returned sender
    pub(super) fn start_turn(app: &mut App) -> UnboundedSender<AgentEvent> {
        assert!(app.running.is_none());
        let tx = app.client.start_test_turn();
        app.receive_events();
        tx
    }

    /// The registry's default effort for the current model (sessions keep their own choice)
    fn registry_effort(app: &App) -> Option<&'static str> {
        llm::REGISTRY.find(&app.model.name()).unwrap().effort
    }

    /// Let the session handle what the test sent its agent channel, then take in its events
    pub(super) fn pump(app: &mut App) -> bool {
        app.client.sync();
        app.receive_events()
    }

    pub(super) fn ask(
        app: &mut App,
        tx: &UnboundedSender<AgentEvent>,
        name: &str,
    ) -> oneshot::Receiver<bool> {
        ask_with(
            app,
            tx,
            name,
            serde_json::json!({}),
            "deletes files recursively",
        )
    }

    fn ask_with(
        app: &mut App,
        tx: &UnboundedSender<AgentEvent>,
        name: &str,
        arguments: serde_json::Value,
        reason: &'static str,
    ) -> oneshot::Receiver<bool> {
        let call = llm::ToolCall {
            id: name.into(),
            name: name.into(),
            arguments,
        };
        let (reply, answer) = oneshot::channel();
        tx.send(AgentEvent::Approve {
            call,
            reason,
            opens: Vec::new(),
            reply,
        })
        .unwrap();
        assert!(pump(app));
        answer
    }

    #[test]
    fn the_approval_panel_shows_the_reason_and_only_allow_or_deny() {
        let mut app = App::new().unwrap();
        let tx = start_turn(&mut app);
        let command = serde_json::json!({"command": "git push origin main"});
        let mut answer = ask_with(&mut app, &tx, "bash", command.clone(), "pushes to a remote");
        let rows = screen(&mut app, 80, 24);
        let text = rows.join("\n");
        assert!(text.contains("◆ bash  git push origin main"), "{text}");
        assert!(text.contains("asks because: pushes to a remote"), "{text}");
        assert!(
            text.contains("› Allow (y)") && text.contains("  Deny (n)"),
            "{text}"
        );
        assert!(
            !text.contains("this turn") && !text.contains("full access"),
            "{text}"
        );
        // The old shortcuts and Shift+Tab do nothing: still asking
        for code in [
            KeyCode::Char('a'),
            KeyCode::Char('t'),
            KeyCode::Char('3'),
            KeyCode::BackTab,
        ] {
            key(&mut app, code);
            assert!(app.is_asking());
        }
        assert!(answer.try_recv().is_err());
        key(&mut app, KeyCode::Char('n'));
        assert!(!answer.try_recv().unwrap());
        assert!(!app.is_asking());

        // Enter allows the highlighted first option
        let mut answer = ask_with(&mut app, &tx, "bash", command, "pushes to a remote");
        key(&mut app, KeyCode::Enter);
        assert!(answer.try_recv().unwrap());
    }

    #[test]
    fn no_permission_badge_and_shift_tab_does_nothing_special() {
        let mut app = App::new().unwrap();
        let row = bottom_row(&mut app, 80);
        assert!(
            !row.contains("always ask") && !row.contains("full access"),
            "{row}"
        );
        let before = screen(&mut app, 80, 24);
        key(&mut app, KeyCode::BackTab);
        assert!(app.toast.text().is_none());
        assert_eq!(screen(&mut app, 80, 24), before);
        // The bottom border's right end is plain border; hovering it isn't a hand any more
        mouse(&mut app, MouseEventKind::Moved, 70, 23);
        assert_ne!(app.pointer, Pointer::Hand);
    }

    #[test]
    fn errors_and_cancellation_close_the_approval_panel() {
        let mut app = App::new().unwrap();
        for cancel in [false, true] {
            let tx = start_turn(&mut app);
            let _answer = ask(&mut app, &tx, "bash");
            assert!(app.is_asking());
            if cancel {
                app.cancel();
            } else {
                tx.send(AgentEvent::Error("failed".into())).unwrap();
                tx.send(AgentEvent::Done).unwrap();
                pump(&mut app);
            }
            assert!(app.running.is_none());
            assert!(!app.is_asking());
            assert!(model_row(&mut app, 80).ends_with("─ deepseek flash high ─╮"));
        }
    }

    /// Where test Apps work, and the home directory to start them with: the screen shows it as ~. Not the checkout,
    /// whose path would be on the screen: it's different on every machine, and may have the words a test looks for
    pub(super) fn workspace() -> (SessionPrompt, PathBuf) {
        let dir = std::env::temp_dir();
        (SessionPrompt::capture_in(dir.clone()).unwrap(), dir)
    }

    /// The whole screen as text, one string per row
    pub(super) fn screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        let frame = terminal.draw(|frame| app.render(frame)).unwrap();
        (0..height)
            .map(|y| (0..width).map(|x| frame.buffer[(x, y)].symbol()).collect())
            .collect()
    }

    pub(super) fn key(app: &mut App, code: KeyCode) {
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
        assert!(rows[5].contains("↑↓ history  /model switch model"));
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
        // Tall enough for the header above the palette
        let rows = screen(&mut app, 80, 30);
        assert!(rows[1].contains("capy  v0.1.0"));
        // The key that skipped it opened the command list
        assert!(rows[3].contains(" Command Palette "), "{rows:#?}");

        // The rest of the typing works as usual, and Enter sends
        for c in "model".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        let rows = screen(&mut app, 80, 40);
        assert!(rows.iter().any(|row| row.contains("› Model")), "{rows:#?}");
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
    fn config_and_model_commands_stay_out_of_the_conversation() {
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
        let row = text.lines().find(|row| row.contains("●  custom"));
        let columns: Vec<_> = row.unwrap().split_whitespace().collect();
        assert_eq!(
            columns,
            [
                "│",
                "●",
                "custom",
                "extra/model",
                "vision",
                "no",
                "key",
                "│"
            ]
        );
        key(&mut app, KeyCode::Esc);
        for command in ["/model anthropic/claude-haiku-5-5", "/config"] {
            send(&mut app, command);
        }
        let text = screen(&mut app, 140, 50).join("\n");
        assert!(text.contains("Startup model  custom/extra/model"), "{text}");
        key(&mut app, KeyCode::PageDown);
        let text = screen(&mut app, 140, 50).join("\n");
        assert!(text.contains("https://custom.example"), "{text}");
        assert_eq!(app.model.id, "claude-haiku-5-5");
        assert!(app.client.history().is_empty() && app.running.is_none());
        // /config shows how this session started; the switch is saved for the next one, the rest of the file kept
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            config.replacen("custom/extra/model", "anthropic/claude-haiku-5-5", 1)
        );
    }

    #[test]
    fn text_only_model_does_not_receive_images_from_history() {
        let mut app = App::new().unwrap();
        app.client
            .push_history(Message::User(vec![UserContent::Image {
                mime: "image/png".into(),
                data: "AA".into(),
            }]));
        app.switch_model("deepseek/deepseek-v4-pro");
        let submission = Submission {
            text: "follow up".into(),
            images: vec![],
        };
        app.send(submission, WaitMode::Steer);
        assert!(app.running.is_none());
        assert_eq!(app.client.history().len(), 1);
        let submission = Submission {
            text: "/model anthropic/claude-opus-5-5".into(),
            images: vec![],
        };
        app.send(submission, WaitMode::Steer);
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
        assert!(app.client.history().is_empty());
    }

    #[test]
    fn header_follows_the_model() {
        let mut app = App::new().unwrap();
        let start = app.model.id.clone();
        let start = start.as_str();
        assert!(screen(&mut app, 80, 24)[2].contains(start));
        let other = llm::REGISTRY.models.iter().find(|m| m.id != start).unwrap();
        app.switch_model(&format!("{}/{}", other.provider, other.id));
        app.update_header();
        let rows = screen(&mut app, 80, 24);
        assert!(rows[2].contains(&other.id), "{rows:#?}");
        assert!(!rows[2].contains(start));
    }

    /// The bottom row (the input box's bottom border) at this width, 24 rows high
    pub(super) fn bottom_row(app: &mut App, width: u16) -> String {
        screen(app, width, 24).pop().unwrap()
    }

    /// The input box's top border, with the model in its right corner, at this width, 24 rows high
    pub(super) fn model_row(app: &mut App, width: u16) -> String {
        let rows = screen(app, width, 24);
        rows.into_iter().rfind(|row| row.starts_with('╭')).unwrap()
    }

    /// Click the model label at 80 columns, wherever the input box's top border is
    fn click_model_label(app: &mut App) {
        let rows = screen(app, 80, 24);
        let row = rows.iter().rposition(|row| row.starts_with('╭')).unwrap();
        click(app, 70, row as u16);
    }

    fn use_model(app: &mut App, name: &str) {
        app.switch_model(name);
        assert_eq!(format!("{}/{}", app.model.provider, app.model.id), name);
    }

    #[test]
    fn model_label_sits_top_right_and_the_bottom_says_where() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join("project");
        std::fs::create_dir(&dir).unwrap();
        let prompt = SessionPrompt::capture_in(dir).unwrap();
        let skills = SkillCatalog::default();
        let mut app =
            App::with_registry_and_skills(&llm::REGISTRY, prompt, Some(home.path()), skills)
                .unwrap();
        let row = model_row(&mut app, 80);
        assert!(row.ends_with("─ deepseek flash high ─╮"), "{row}");
        // Nothing else is down there
        let bottom = bottom_row(&mut app, 80);
        assert_eq!(bottom, format!("╰{} ~/project ─╯", "─".repeat(66)));
    }

    #[test]
    fn model_label_follows_a_switch() {
        let mut app = App::new().unwrap();
        model_row(&mut app, 80);
        use_model(&mut app, "anthropic/claude-opus-5-5");
        let row = model_row(&mut app, 80);
        assert!(row.ends_with("─ opus 5.5 high ─╮"), "{row}");
        assert!(!row.contains("deepseek"));
    }

    #[test]
    fn model_label_drops_the_effort_then_hides() {
        let mut app = App::new().unwrap();
        use_model(&mut app, "anthropic/claude-opus-5-5");
        // 2 corner cells on each side; the full label is 15 cells
        assert_eq!(model_row(&mut app, 19), "╭─ opus 5.5 high ─╮");
        assert_eq!(model_row(&mut app, 18), "╭───── opus 5.5 ─╮");
        assert_eq!(model_row(&mut app, 14), "╭─ opus 5.5 ─╮");
        assert_eq!(model_row(&mut app, 13), "╭───────────╮");
        for width in 4..=80 {
            let row = model_row(&mut app, width);
            let cells: Vec<char> = row.chars().collect();
            assert_eq!(cells[0], '╭', "{width}: {row}");
            assert_eq!(cells[cells.len() - 1], '╮', "{width}: {row}");
            assert!(
                !row.contains("opus") || row.contains(" opus 5.5 "),
                "{width}: {row}"
            );
        }
    }

    #[test]
    fn model_label_hides_during_approval() {
        let mut app = App::new().unwrap();
        model_row(&mut app, 80);
        assert!(app.model_label.contains(Position::new(70, 19)));
        let tx = start_turn(&mut app);
        let _answer = ask(&mut app, &tx, "bash");
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(!text.contains("deepseek flash"), "{text}");
        // Gone for the mouse too: no hand pointer, no click
        assert!(!app.model_label.contains(Position::new(70, 19)));
    }

    pub(super) fn send(app: &mut App, text: &str) {
        let submission = Submission {
            text: text.into(),
            images: vec![],
        };
        app.send(submission, WaitMode::Steer);
        app.update_header();
    }

    pub(super) fn mouse(app: &mut App, kind: MouseEventKind, column: u16, row: u16) {
        let event = MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(event).unwrap();
        app.update_header();
    }

    pub(super) fn click(app: &mut App, column: u16, row: u16) {
        mouse(
            app,
            MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
            column,
            row,
        );
        mouse(
            app,
            MouseEventKind::Up(ratatui::crossterm::event::MouseButton::Left),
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
    pub(super) fn row_of(rows: &[String], text: &str) -> u16 {
        rows.iter().position(|row| row.contains(text)).unwrap() as u16
    }

    /// The open page's name, from the box's title. None: no page on screen
    pub(super) fn page(app: &mut App) -> Option<String> {
        let title = modal(app).first()?.clone();
        let (_, name) = title.split_once(" › ")?;
        Some(name.split(' ').next()?.to_string())
    }

    /// The palette's box on an 80×24 screen, without its left and right border: the title, the filter line, a blank
    /// line, the rows, a blank line, the bottom line and the border. Empty while it's closed
    pub(super) fn modal(app: &mut App) -> Vec<String> {
        let rows = screen(app, 80, 24);
        let Some(top) = rows
            .iter()
            .position(|row| row.contains(" Command Palette "))
        else {
            return Vec::new();
        };
        // By column: a message's bullet may stand to the left of the box
        let end = rows
            .iter()
            .position(|row| row.chars().nth(2) == Some('╰'))
            .unwrap();
        rows[top..=end]
            .iter()
            .map(|row| {
                let inside: String = row.chars().skip(3).take(74).collect();
                inside.trim().to_string()
            })
            .collect()
    }

    /// The bottom line of the box
    pub(super) fn note(app: &mut App) -> String {
        let modal = modal(app);
        modal[modal.len() - 2].clone()
    }

    /// The error at the bottom of the box, all of its lines
    pub(super) fn failure(app: &mut App) -> String {
        let mut lines = modal(app);
        lines.pop();
        let start = lines.iter().position(|line| line.starts_with('✗')).unwrap();
        let text = lines[start..].join(" ");
        text.trim_start_matches("✗ ").to_string()
    }

    /// The text on the accent bar
    fn on_bar(app: &mut App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buf = terminal.backend().buffer();
        let bar: String = buf
            .content()
            .iter()
            .filter(|cell| cell.bg == ACCENT)
            .map(|cell| cell.symbol())
            .collect();
        bar.trim().to_string()
    }

    /// The whole input box, as text
    pub(super) fn draft(app: &App) -> String {
        app.input.draft().text
    }

    #[test]
    fn slash_model_opens_its_page_on_the_current_model() {
        let mut app = App::new().unwrap();
        typed(&mut app, "/");
        let list = screen(&mut app, 80, 24);
        typed(&mut app, "model");
        key(&mut app, KeyCode::Enter);
        let rows = screen(&mut app, 80, 24);
        // The same box as the command list's
        assert!(rows[0].starts_with("  ╭─ Command Palette › Model ─"));
        assert!(rows[17].starts_with("  ╰──") && list[17].starts_with("  ╰──"));
        assert!(rows[1].starts_with("  │ >  "), "{rows:#?}");
        assert!(
            rows[3].contains("│  ●  deepseek    deepseek-flash "),
            "{rows:#?}"
        );
        assert!(on_bar(&mut app).contains("‹ high ›"));
        assert!(
            rows[4].contains("│                 deepseek-v4-pro "),
            "{rows:#?}"
        );
        assert_eq!(
            note(&mut app),
            "↑↓ choose · ←→ effort · Enter switch · Esc back"
        );
        // Nothing went into the conversation
        assert!(app.messages.dump().is_empty());
        assert!(app.client.history().is_empty() && app.running.is_none());
    }

    #[test]
    fn model_page_keys_wrap_and_enter_switches_quietly() {
        let mut app = App::new().unwrap();
        let before = screen(&mut app, 80, 24);
        open_with_keys(&mut app);
        // Up from the first model wraps to the last one
        key(&mut app, KeyCode::Up);
        assert!(on_bar(&mut app).contains("claude-haiku-5-5"));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app), None);
        assert_eq!(app.model.name(), "anthropic/claude-haiku-5-5");
        let toast = app.toast.text().unwrap();
        assert!(
            toast.starts_with("Switched to anthropic/claude-haiku-5-5 · medium"),
            "{toast}"
        );
        app.toast = Toast::default();
        let rows = screen(&mut app, 80, 24);
        // The label and the header show the new model
        assert!(rows[19].ends_with("─ haiku 5.5 medium ─╮"), "{rows:#?}");
        assert!(rows[2].contains("claude-haiku-5-5"), "{rows:#?}");
        // and nothing was added to the conversation or left in the input box
        assert_eq!(rows[6..19], before[6..19]);
        assert_eq!(rows[20..22], before[20..22]);
        key(&mut app, KeyCode::Char('x'));
        assert_eq!(draft(&app), "x");
    }

    #[test]
    fn model_page_previews_effort_until_confirmed() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        key(&mut app, KeyCode::Right);
        assert!(on_bar(&mut app).contains("‹ max ›"));
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Left);
        assert!(on_bar(&mut app).contains("‹ low ›"));
        key(&mut app, KeyCode::Left);
        assert!(on_bar(&mut app).contains("‹ max ›"));
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.model.id, "claude-haiku-5-5");
        assert!(model_row(&mut app, 80).contains(" haiku 5.5 low "));

        open_with_keys(&mut app);
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.model.effort, Some("low"));
        // Back on the command list; Enter opens the page again, on the effort in use
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Left);
        key(&mut app, KeyCode::Enter);
        assert!(
            app.toast
                .text()
                .unwrap()
                .starts_with("Switched to anthropic/claude-haiku-5-5 · max")
        );
        // The shared registry keeps the model's default
        assert_eq!(registry_effort(&app), Some("medium"));
    }

    #[test]
    fn clicking_effort_arrows_keeps_the_page_open() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        key(&mut app, KeyCode::Up);
        for (arrow, expected) in [('›', "high"), ('‹', "medium")] {
            let rows = screen(&mut app, 80, 24);
            let y = row_of(&rows, "claude-haiku-5-5  ");
            let x = rows[usize::from(y)].rsplit_once(arrow).unwrap().0;
            click(&mut app, x.chars().count() as u16, y);
            assert!(on_bar(&mut app).contains(&format!("‹ {expected} ›")));
        }
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
    }

    #[test]
    fn effort_page_marks_filters_and_confirms_without_a_message() {
        let mut app = App::new().unwrap();
        use_model(&mut app, "anthropic/claude-opus-5-5");
        let before = screen(&mut app, 80, 24);
        send(&mut app, "/effort");
        assert_eq!(page(&mut app).as_deref(), Some("Effort"));
        assert_eq!(on_bar(&mut app), "●  high");
        // Not opened from the command list, so there is nothing to go back to
        assert_eq!(note(&mut app), "↑↓ choose · Enter switch · Esc close");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Down);
        assert_eq!(on_bar(&mut app), "xhigh");
        key(&mut app, KeyCode::Esc);
        assert!(modal(&mut app).is_empty());
        assert_eq!(app.model.effort, Some("high"));

        send(&mut app, "/effort");
        key(&mut app, KeyCode::Char('X'));
        assert_eq!(on_bar(&mut app), "xhigh");
        key(&mut app, KeyCode::Enter);
        assert!(modal(&mut app).is_empty());
        assert_eq!(app.toast.text(), Some("Effort: xhigh"));
        app.toast = Toast::default();
        let after = screen(&mut app, 80, 24);
        assert_eq!(before[6..19], after[6..19]);
        assert!(after[19].contains(" opus 5.5 xhigh "));
        assert!(app.client.history().is_empty() && app.running.is_none());
    }

    #[test]
    fn direct_effort_is_local_and_remembered_per_model() {
        let mut app = App::new().unwrap();
        use_model(&mut app, "anthropic/claude-opus-5-5");
        assert_eq!(
            app.effort_levels(),
            ["low", "medium", "high", "xhigh", "max"]
        );
        send(&mut app, "/effort max");
        assert_eq!(app.toast.text(), Some("Effort: max"));
        assert_eq!(page(&mut app), None);
        use_model(&mut app, "anthropic/claude-haiku-5-5");
        assert_eq!(app.model.effort, Some("medium"));
        send(&mut app, "/effort low");
        use_model(&mut app, "anthropic/claude-opus-5-5");
        assert!(model_row(&mut app, 80).contains(" opus 5.5 max "));
        open_with_keys(&mut app);
        assert!(on_bar(&mut app).contains("‹ max ›"));
        let rows = screen(&mut app, 80, 24);
        assert!(rows[usize::from(row_of(&rows, "claude-haiku-5-5"))].contains(" low "));
        for _ in 0..3 {
            key(&mut app, KeyCode::Down);
        }
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.model.id, "claude-haiku-5-5");
        assert_eq!(app.model.effort, Some("low"));
        assert!(app.client.history().is_empty() && app.running.is_none());
    }

    /// The App and the directory of its config file. Keep the directory alive for the test: picks save into it
    fn app_with_plain_model() -> (App, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            r#"
            model = "deepseek/plain"
            [[models]]
            provider = "deepseek"
            id = "plain"
            api = "openai"
        "#,
        )
        .unwrap();
        let registry = Box::leak(Box::new(llm::Registry::load(Some(&path))));
        (App::with_registry(registry).unwrap(), dir)
    }

    #[test]
    fn effort_rejects_unsupported_invalid_and_busy_changes() {
        let (mut app, _dir) = app_with_plain_model();
        assert!(app.effort_levels().is_empty());
        for command in ["/effort", "/effort max"] {
            send(&mut app, command);
            assert_eq!(app.toast.text(), Some("plain has no effort setting"));
            assert_eq!(page(&mut app), None);
        }
        use_model(&mut app, "anthropic/claude-opus-5-5");
        for command in ["/effort huge", "/effort max low"] {
            send(&mut app, command);
            assert!(app.toast.text().unwrap().contains("Unknown effort"));
        }
        let _tx = start_turn(&mut app);
        send(&mut app, "/effort max");
        assert_eq!(app.toast.text(), Some("Wait until this reply finishes"));
        assert_eq!(app.model.effort, Some("high"));
        assert!(app.client.history().is_empty());
    }

    #[test]
    fn esc_or_the_current_model_changes_nothing() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Esc);
        assert_eq!(page(&mut app), None);
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
        assert!(app.toast.text().is_none());
        // Confirm the current model and its current effort.
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        assert!(modal(&mut app).is_empty());
        assert!(app.toast.text().is_none());
        assert_eq!(draft(&app), "");
    }

    #[test]
    fn picks_are_saved_to_the_config_file_and_used_on_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        std::fs::write(
            &path,
            "# my settings\n[providers.deepseek]\napi_key_env = \"DS\"\n",
        )
        .unwrap();
        let start = || {
            let registry = Box::leak(Box::new(llm::Registry::load(Some(&path))));
            App::with_registry(registry).unwrap()
        };
        let mut app = start();
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
        // A pick on the page: Sonnet at xhigh
        open_with_keys(&mut app);
        app.on_paste("sonnet-5-5".into());
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.model.effort, Some("xhigh"));
        let text = std::fs::read_to_string(&path).unwrap();
        // New top-level keys go before the first table; the comment stays with the table it sat above
        assert!(
            text.contains("# my settings\n[providers.deepseek]"),
            "{text}"
        );
        assert!(
            text.contains("model = \"anthropic/claude-sonnet-5-5\""),
            "{text}"
        );
        assert!(text.contains("effort = \"xhigh\""), "{text}");
        assert!(text.contains("api_key_env = \"DS\""), "{text}");

        let mut app = start();
        assert_eq!(app.model.name(), "anthropic/claude-sonnet-5-5");
        assert_eq!(app.model.effort, Some("xhigh"));
        assert!(model_row(&mut app, 80).contains(" sonnet 5.5 xhigh "));
        assert!(app.client.snapshot.warnings.is_empty());
        // /effort back to the default drops the line; /model by name saves too
        send(&mut app, "/effort high");
        assert!(!std::fs::read_to_string(&path).unwrap().contains("effort"));
        send(&mut app, "/model anthropic/claude-haiku-5-5");
        let app = start();
        assert_eq!(app.model.name(), "anthropic/claude-haiku-5-5");
        assert_eq!(app.model.effort, Some("medium"));
    }

    #[test]
    fn enter_switches_with_the_effort_shown_on_a_filtered_row() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        app.on_paste("claude".into());
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Right);
        let bar = on_bar(&mut app);
        assert!(bar.contains("claude-opus-5-5") && bar.contains("‹ xhigh ›"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app), None);
        assert_eq!(app.model.name(), "anthropic/claude-opus-5-5");
        assert_eq!(app.model.effort, Some("xhigh"));
        assert!(model_row(&mut app, 80).contains(" opus 5.5 xhigh "));
    }

    #[test]
    fn unchanged_effort_closes_quietly_and_plain_model_switches_directly() {
        let (mut app, _dir) = app_with_plain_model();
        use_model(&mut app, "anthropic/claude-opus-5-5");
        open_with_keys(&mut app);
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app), None);
        assert!(app.toast.text().is_none());

        open_with_keys(&mut app);
        app.on_paste("plain".into());
        key(&mut app, KeyCode::Right);
        assert_eq!(note(&mut app), "↑↓ choose · Enter switch · Esc back");
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app), None);
        assert_eq!(app.model.id, "plain");
        assert_eq!(app.model.effort, None);
    }

    #[test]
    fn deepseek_models_offer_four_levels() {
        for id in ["deepseek-v4-pro", "deepseek-flash"] {
            // A new one each time: the note about a switch covers the row for a while
            let mut app = App::new().unwrap();
            open_with_keys(&mut app);
            app.on_paste(id.into());
            let row = on_bar;
            assert!(row(&mut app).contains("‹ high ›"));
            // ←→ go through none, low, high, max, wrapping around
            key(&mut app, KeyCode::Left);
            assert!(row(&mut app).contains("‹ low ›"));
            key(&mut app, KeyCode::Left);
            assert!(row(&mut app).contains("‹ none ›"));
            key(&mut app, KeyCode::Left);
            assert!(row(&mut app).contains("‹ max ›"));
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.model.id, id);
            assert_eq!(app.model.effort, Some("max"));
        }
    }

    #[test]
    fn the_status_says_what_the_turn_does() {
        let mut app = App::new().unwrap();
        let tx = start_turn(&mut app);
        let status = |app: &mut App| app.status().map(|status| status_title(status).to_string());
        let says = |app: &mut App, word: &str| {
            pump(app);
            let shown = status(app).unwrap_or_default();
            assert!(shown.starts_with(&format!(" ✻ {word} ")), "{shown}");
            assert!(input_top_row(app, 80).contains(&shown));
        };
        tx.send(AgentEvent::RequestStart).unwrap();
        says(&mut app, "waiting");
        let thinking = || AgentEvent::Stream(StreamEvent::ThinkingDelta("hmm".into()));
        tx.send(thinking()).unwrap();
        tx.send(thinking()).unwrap();
        says(&mut app, "thinking");
        tx.send(AgentEvent::Stream(StreamEvent::TextDelta("Let me".into())))
            .unwrap();
        says(&mut app, "writing");
        let start = StreamEvent::ToolCallStart {
            name: "bash".into(),
        };
        tx.send(AgentEvent::Stream(start)).unwrap();
        says(&mut app, "calling bash");

        let call = llm::ToolCall {
            id: "c1".into(),
            name: "bash".into(),
            arguments: serde_json::json!({"command": "ls"}),
        };
        tx.send(AgentEvent::Reply(llm::AssistantMessage {
            content: vec![
                llm::AssistantContent::Text("Let me".into()),
                llm::AssistantContent::ToolCall(call),
            ],
            stop: llm::StopReason::ToolUse,
        }))
        .unwrap();
        pump(&mut app);
        assert_eq!(app.status(), None);
        tx.send(AgentEvent::ToolStart("c1".into())).unwrap();
        says(&mut app, "running bash");
        tx.send(AgentEvent::ToolResult(llm::ToolResult {
            call_id: "c1".into(),
            content: "a".into(),
            is_error: false,
            images: Vec::new(),
        }))
        .unwrap();
        pump(&mut app);
        assert_eq!(app.status(), None);
        // The next request waits again
        tx.send(AgentEvent::RequestStart).unwrap();
        says(&mut app, "waiting");
        tx.send(AgentEvent::Done).unwrap();
        pump(&mut app);
        assert_eq!(app.status(), None);
    }

    #[test]
    fn effort_none_shows_waiting_then_only_the_text_reply() {
        let mut app = App::new().unwrap();
        send(&mut app, "/effort none");
        assert_eq!(app.toast.text(), Some("Effort: none"));
        assert!(model_row(&mut app, 80).ends_with("─ deepseek flash none ─╮"));
        assert!(app.client.history().is_empty());

        let tx = start_turn(&mut app);
        tx.send(AgentEvent::RequestStart).unwrap();
        pump(&mut app);
        assert!(input_top_row(&mut app, 80).contains("waiting"));
        tx.send(AgentEvent::Stream(StreamEvent::TextDelta("hello".into())))
            .unwrap();
        tx.send(AgentEvent::Reply(llm::AssistantMessage {
            content: vec![llm::AssistantContent::Text("hello".into())],
            stop: llm::StopReason::EndTurn,
        }))
        .unwrap();
        tx.send(AgentEvent::Done).unwrap();
        pump(&mut app);
        let rows = screen(&mut app, 80, 24);
        let body: Vec<_> = rows[6..19]
            .iter()
            .filter(|line| !line.trim().is_empty())
            .collect();
        assert_eq!(body.len(), 1, "{rows:#?}");
        assert!(body[0].contains("hello"));
        assert!(!rows[19].contains("waiting") && !rows[19].contains("thinking"));
    }

    #[test]
    fn a_page_filters_and_handles_no_match() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        typed(&mut app, "OPUS");
        let shown = modal(&mut app);
        assert_eq!(shown[1], "> OPUS");
        assert!(shown[3].starts_with("anthropic   claude-opus-5-6"));
        assert!(shown[4].starts_with("claude-opus-5-5"), "{shown:#?}");
        assert_eq!(shown[5], "");
        // The filter is the page's own: the input box keeps what was typed for the command list
        assert_eq!(draft(&app), "/model");
        typed(&mut app, "zz");
        assert_eq!(modal(&mut app)[3], "no matching model");
        // Enter does nothing: still open, same model
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app).as_deref(), Some("Model"));
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
        key(&mut app, KeyCode::Backspace);
        key(&mut app, KeyCode::Backspace);
        key(&mut app, KeyCode::Right);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.model.name(), "anthropic/claude-opus-5-6");
        assert_eq!(app.model.effort, Some("high"));
        assert!(
            app.toast
                .text()
                .unwrap()
                .starts_with("Switched to anthropic/claude-opus-5-6 · high")
        );
    }

    #[test]
    fn clicking_a_page_row_switches_and_shows_the_hand() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        let rows = screen(&mut app, 80, 24);
        let sonnet = row_of(&rows, "claude-sonnet-5-5");
        mouse(&mut app, MouseEventKind::Moved, 20, sonnet);
        assert_eq!(app.pointer, Pointer::Hand);
        // Hovering moves the highlight there
        assert!(on_bar(&mut app).contains("claude-sonnet-5-5"));
        // The border gets the arrow
        mouse(&mut app, MouseEventKind::Moved, 20, 2);
        assert_eq!(app.pointer, Pointer::Arrow);
        click(&mut app, 20, sonnet);
        assert_eq!(page(&mut app), None);
        assert_eq!(app.model.name(), "anthropic/claude-sonnet-5-5");
        assert_eq!(app.model.effort, Some("high"));
    }

    #[test]
    fn during_a_reply_only_the_info_pages_open_and_the_palette_says_why() {
        let mut app = App::new().unwrap();
        bottom_row(&mut app, 80);
        let tx = start_turn(&mut app);
        for name in ["new", "resume", "model", "effort"] {
            typed(&mut app, &format!("/{name}"));
            key(&mut app, KeyCode::Enter);
            assert_eq!(page(&mut app), None);
            assert_eq!(note(&mut app), "✗ Wait until this reply finishes");
            // In the palette, which stays open, and nowhere else
            assert!(app.toast.text().is_none());
            assert_eq!(draft(&app), format!("/{name}"));
            // Typing takes it away
            key(&mut app, KeyCode::Backspace);
            assert!(!note(&mut app).contains('✗'));
            ctrl(&mut app, 'u');
        }
        for (name, title) in [("config", "Config"), ("skills", "Skills"), ("mcp", "MCP")] {
            typed(&mut app, &format!("/{name}"));
            key(&mut app, KeyCode::Enter);
            assert_eq!(page(&mut app).as_deref(), Some(title));
            // Esc leaves the page and then the list; it doesn't cancel the reply
            key(&mut app, KeyCode::Esc);
            key(&mut app, KeyCode::Esc);
            assert!(modal(&mut app).is_empty() && app.running.is_some());
            ctrl(&mut app, 'u');
        }
        // With no palette open there is only the toast: the label, and a typed line
        click_model_label(&mut app);
        assert_eq!(app.toast.text(), Some("Wait until this reply finishes"));
        app.toast = Toast::default();
        typed(&mut app, "/model deepseek/deepseek-v4-pro");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.toast.text(), Some("Wait until this reply finishes"));
        assert_eq!(draft(&app), "/model deepseek/deepseek-v4-pro");
        ctrl(&mut app, 'u');

        // An approval goes in front of an open page, which is back afterwards
        typed(&mut app, "/config");
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app).as_deref(), Some("Config"));
        let mut answer = ask(&mut app, &tx, "bash");
        let rows = screen(&mut app, 80, 24);
        assert!(rows.iter().any(|row| row.contains("Approval needed")));
        assert!(modal(&mut app).is_empty());
        key(&mut app, KeyCode::Char('y'));
        pump(&mut app);
        assert_eq!(answer.try_recv(), Ok(true));
        assert_eq!(page(&mut app).as_deref(), Some("Config"));
    }

    #[test]
    fn a_reply_that_starts_behind_a_page_is_an_error_on_it() {
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        // Another client on the same thread sent something
        let _tx = start_turn(&mut app);
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app).as_deref(), Some("Model"));
        assert!(note(&mut app).starts_with("✗ "), "{}", note(&mut app));
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
        key(&mut app, KeyCode::Down);
        assert!(!note(&mut app).contains('✗'));
    }

    #[test]
    fn esc_goes_back_to_the_command_list_as_it_was_and_then_closes() {
        let mut app = App::new().unwrap();
        typed(&mut app, "/c");
        // compact, config, mcp, update: the third one
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Down);
        let list = screen(&mut app, 80, 24);
        for _ in 0..2 {
            key(&mut app, KeyCode::Enter);
            assert_eq!(page(&mut app).as_deref(), Some("MCP"));
            assert!(note(&mut app).ends_with("Esc back"));
            // Typing on a text page goes nowhere, least of all into the box behind it
            typed(&mut app, "x");
            key(&mut app, KeyCode::Esc);
            assert_eq!(screen(&mut app, 80, 24), list);
        }
        key(&mut app, KeyCode::Esc);
        assert!(modal(&mut app).is_empty());
        assert_eq!(draft(&app), "");
        assert!(app.messages.dump().is_empty());
        // Ctrl+C quits from a page too
        typed(&mut app, "/con");
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app).as_deref(), Some("Config"));
        ctrl(&mut app, 'c');
        assert!(app.exit);
    }

    #[test]
    fn a_command_leaves_the_draft_below_it_alone() {
        let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);
        // "/con" and a draft below it, with the cursor on the first line
        let above = |line: &str| {
            let mut app = App::new().unwrap();
            app.on_paste("my draft".into());
            app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
            app.on_key(shift_enter);
            key(&mut app, KeyCode::Up);
            typed(&mut app, line);
            app
        };
        // From the list: pages keep the line for Esc to go back to, and drop it once something is chosen
        for (line, title) in [("/con", "Config"), ("/sk", "Skills"), ("/mc", "MCP")] {
            let mut app = above(line);
            key(&mut app, KeyCode::Enter);
            assert_eq!(page(&mut app).as_deref(), Some(title));
            assert_eq!(draft(&app), format!("{line}\nmy draft"));
            assert!(app.running.is_none() && app.messages.dump().is_empty());
        }
        // As it was before the "/", the empty line for the command included
        let unchanged = |app: &App| {
            let draft = app.input.draft();
            draft.text == "\nmy draft" && draft.cursor == (0, 0)
        };
        for line in ["/mod", "/eff"] {
            let mut app = above(line);
            key(&mut app, KeyCode::Enter);
            key(&mut app, KeyCode::Down);
            key(&mut app, KeyCode::Enter);
            assert_eq!(page(&mut app), None);
            assert!(unchanged(&app), "{}", draft(&app));
            assert!(app.toast.text().is_some() && app.messages.dump().is_empty());
        }
        let mut app = above("/ne");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.toast.text(), Some("New thread"));
        assert!(unchanged(&app), "{}", draft(&app));
        // Typed out, with the list closed: the same, and with arguments
        let mut app = above("/model anthropic/claude-opus-5-5");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.model.name(), "anthropic/claude-opus-5-5");
        assert!(unchanged(&app), "{}", draft(&app));
        // Also with the cursor in the draft
        let mut app = above("/effort max");
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.toast.text(), Some("Effort: max"));
        assert!(unchanged(&app), "{}", draft(&app));
        // Pasted in one piece with the draft, only its line goes
        let mut app = App::new().unwrap();
        app.on_paste("/config\nmy draft".into());
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app).as_deref(), Some("Config"));
        assert_eq!(draft(&app), "my draft");
        key(&mut app, KeyCode::Esc);
        assert!(modal(&mut app).is_empty());
        // A message that only looks like one is still a message
        let mut app = above("/config please");
        key(&mut app, KeyCode::Enter);
        assert!(app.running.is_some());
        assert_eq!(draft(&app), "");
    }

    #[test]
    fn a_skill_chosen_in_the_list_is_sent_without_the_draft_below_it() {
        let (mut app, _workspace, _home) = app_with_temp_skills();
        typed(&mut app, "/rev");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        app.on_paste("my draft".into());
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Enter);
        assert!(app.running.is_some());
        assert_eq!(draft(&app), "my draft");
        let shown = app.messages.dump();
        assert!(shown.last().unwrap().contains(": /review\n"), "{shown:#?}");
        // Typed out with text on the lines below, the text is the skill's
        app.cancel();
        app.input.set_draft(input::Draft::default());
        app.on_paste("/review\nthis file".into());
        key(&mut app, KeyCode::Enter);
        assert_eq!(draft(&app), "");
        let shown = app.messages.dump();
        assert!(shown.last().unwrap().contains("/review\nthis file"));
    }

    #[test]
    fn a_text_page_scrolls_and_leaves_the_messages_behind_it_alone() {
        // Its own models make the page longer than its box. The built-in ones alone may fit: how many lines
        // they take depends on the API keys in the environment.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config: String = (0..10)
            .map(|i| {
                format!(
                    "[[models]]\nprovider = \"custom{i}\"\nid = \"model\"\napi = \"openai\"\n\
                     base_url = \"https://custom.example\"\napi_key_env = \"CAPY_TEST_UNSET_E9366AFD1E41\"\n"
                )
            })
            .collect();
        std::fs::write(&path, config).unwrap();
        let registry = Box::leak(Box::new(llm::Registry::load(Some(&path))));
        let mut app = App::with_registry(registry).unwrap();
        for i in 0..30 {
            app.messages
                .push_local(Role::Assistant, format!("line {i}"));
        }
        typed(&mut app, "/config");
        key(&mut app, KeyCode::Enter);
        // Beside the page and below it
        let around = |app: &mut App| {
            let mut rows = screen(app, 80, 24);
            let below = rows.split_off(18);
            let beside = rows.iter().map(|row| row.chars().take(2).collect());
            beside.chain(below).collect::<Vec<String>>()
        };
        let behind = around(&mut app);
        let top = modal(&mut app)[1].clone();
        assert!(top.starts_with("Config file"), "{top}");
        key(&mut app, KeyCode::PageDown);
        assert_ne!(modal(&mut app)[1], top);
        key(&mut app, KeyCode::PageUp);
        assert_eq!(modal(&mut app)[1], top);
        mouse(&mut app, MouseEventKind::ScrollDown, 10, 6);
        assert_ne!(modal(&mut app)[1], top);
        assert_eq!(around(&mut app), behind);
        // Over text the pointer is the text one, on the border the arrow
        mouse(&mut app, MouseEventKind::Moved, 10, 6);
        assert_eq!(app.pointer, Pointer::Text);
        mouse(&mut app, MouseEventKind::Moved, 10, 0);
        assert_eq!(app.pointer, Pointer::Arrow);
        // A drag past the bottom scrolls on, on time
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 10, 6);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 10, 22);
        assert!(app.next_autoscroll().is_some() && !app.messages.is_selecting());
        assert!(app.next_wakeup().is_some());
    }

    #[test]
    fn pages_have_the_cursor_on_their_filter_line_or_none() {
        let cursor = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| app.render(frame)).unwrap();
            let visible = terminal.backend().cursor_visible();
            visible.then(|| terminal.get_cursor_position().unwrap())
        };
        let mut app = App::new().unwrap();
        open_with_keys(&mut app);
        typed(&mut app, "cl");
        assert_eq!(cursor(&mut app), Some(Position::new(8, 1)));
        key(&mut app, KeyCode::Esc);
        ctrl(&mut app, 'u');
        typed(&mut app, "/config");
        key(&mut app, KeyCode::Enter);
        assert_eq!(cursor(&mut app), None);
    }

    #[test]
    fn clicking_the_model_label_opens_the_model_page() {
        let mut app = App::new().unwrap();
        model_row(&mut app, 80);
        assert!(app.model_label.contains(Position::new(70, 19)));
        mouse(&mut app, MouseEventKind::Moved, 70, 19);
        assert_eq!(app.pointer, Pointer::Hand);
        typed(&mut app, "a draft");
        click(&mut app, 70, 19);
        assert_eq!(page(&mut app).as_deref(), Some("Model"));
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
        // Nothing to go back to: Esc closes, and the box is as it was
        assert!(note(&mut app).ends_with("Esc close"));
        key(&mut app, KeyCode::Esc);
        assert!(modal(&mut app).is_empty());
        assert_eq!(draft(&app), "a draft");
        // With the command list open it goes back there
        ctrl(&mut app, 'u');
        typed(&mut app, "/");
        click(&mut app, 70, 19);
        assert!(note(&mut app).ends_with("Esc back"));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.model.name(), "deepseek/deepseek-v4-pro");
        assert_eq!(draft(&app), "");
    }

    #[test]
    fn a_small_terminal_still_shows_the_page_and_a_row() {
        for (width, height) in [(80, 5), (80, 8), (30, 8), (24, 24)] {
            let mut app = App::new().unwrap();
            open_with_keys(&mut app);
            let rows = screen(&mut app, width, height);
            assert!(rows.iter().any(|r| r.contains(" Model ")), "{rows:#?}");
            assert!(
                rows.iter()
                    .any(|r| r.contains("●") && r.contains("deepseek")),
                "{rows:#?}"
            );
            // Moving the cursor keeps it in view, even with a single row
            key(&mut app, KeyCode::Down);
            let rows = screen(&mut app, width, height);
            assert!(rows.iter().any(|r| r.contains("deepseek-v4-")), "{rows:#?}");
        }
    }

    #[test]
    fn slash_model_with_a_name_still_switches_directly() {
        let mut app = App::new().unwrap();
        send(&mut app, "/model anthropic/claude-opus-5-5");
        assert_eq!(page(&mut app), None);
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

    pub(super) fn typed(app: &mut App, text: &str) {
        for c in text.chars() {
            key(app, KeyCode::Char(c));
        }
    }

    fn ctrl(app: &mut App, c: char) {
        app.on_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    /// The palette's rows on an 80×24 screen, "agent  model" each. Empty while it's closed
    fn popup_rows(app: &mut App) -> Vec<String> {
        let rows = screen(app, 80, 24);
        let Some(top) = rows
            .iter()
            .position(|row| row.contains(" Command Palette "))
        else {
            return Vec::new();
        };
        // Below the border, the filter line and a blank line, up to the next blank line
        rows[top + 3..]
            .iter()
            .map(|row| row.split('│').nth(1).unwrap_or("").trim().to_string())
            .take_while(|row| !row.is_empty())
            .collect()
    }

    /// The highlighted one of popup_rows
    fn popup_selected(app: &mut App) -> String {
        let rows = popup_rows(app);
        // A longer list is scrolled until the highlighted one is the last
        rows[app.command_popup.selected().min(rows.len() - 1)].clone()
    }

    /// The screen row of the palette's row for a command
    fn popup_row_of(app: &mut App, name: &str) -> u16 {
        let rows = popup_rows(app);
        let index = rows.iter().position(|row| row.ends_with(name)).unwrap();
        let top = row_of(&screen(app, 80, 24), " Command Palette ");
        top + 3 + index as u16
    }

    #[test]
    fn slash_lists_the_commands_and_typing_narrows_them() {
        let mut app = App::new().unwrap();
        typed(&mut app, "/");
        let rows = screen(&mut app, 80, 24);
        // In the middle of the message area; the input box stays where it was
        assert!(rows[0].starts_with("  ╭─ Command Palette ──"), "{rows:#?}");
        assert!(rows[1].starts_with("  │ >  "), "{rows:#?}");
        assert!(
            rows[16].starts_with("  │  Start a new thread  "),
            "{rows:#?}"
        );
        assert!(rows[17].starts_with("  ╰──") && rows[17].trim_end().ends_with("─ 1/16 ─╯"));
        assert!(rows[19].starts_with("╭──"));
        // Which shows nothing, not even what an empty one says
        assert_eq!(rows[20], format!("│{}│", " ".repeat(78)));
        // The last four are further down. /md still runs, but isn't offered
        assert_eq!(
            popup_rows(&mut app),
            [
                "thread  new",
                "thread  resume",
                "thread  compact",
                "thread  undo",
                "thread  redo",
                "thread  diff",
                "agent  model",
                "agent  effort",
                "agent  tasks",
                "agent  sandbox",
                "agent  allow",
                "agent  skills",
            ]
        );
        typed(&mut app, "C");
        // The names that start with it, then the one with it inside, then the rest of the category
        assert_eq!(
            popup_rows(&mut app),
            [
                "thread  compact",
                "capy  config",
                "agent  mcp",
                "capy  help",
                "capy  update"
            ]
        );
        let rows = screen(&mut app, 80, 24);
        assert!(rows[0].contains("Command Palette") && rows[17].starts_with("  ╰──"));
        assert!(rows[1].starts_with("  │ > C "), "{rows:#?}");
        assert!(rows[16].contains("Summarize the conversation to free up context"));
        typed(&mut app, "x");
        assert!(popup_rows(&mut app).is_empty());
        assert!(!app.command_popup.contains(Position::new(3, 10)));
        assert_eq!(app.input.command_line(), Some("/Cx"));
    }

    #[test]
    fn the_cursor_is_on_the_palettes_filter_line_while_it_is_open() {
        let cursor = |app: &mut App| {
            let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
            terminal.draw(|frame| app.render(frame)).unwrap();
            terminal.get_cursor_position().unwrap()
        };
        let mut app = App::new().unwrap();
        typed(&mut app, "/ef");
        assert_eq!(cursor(&mut app), Position::new(8, 1));
        // It follows the input box's cursor, and typing goes in there
        key(&mut app, KeyCode::Left);
        assert_eq!(cursor(&mut app), Position::new(7, 1));
        key(&mut app, KeyCode::Backspace);
        assert_eq!(app.input.command_line(), Some("/f"));
        assert_eq!(cursor(&mut app), Position::new(6, 1));
        // Closed, it goes back to the input box
        key(&mut app, KeyCode::Esc);
        assert_eq!(cursor(&mut app), Position::new(2, 20));
    }

    #[test]
    fn nothing_under_the_palette_reacts_to_the_mouse() {
        let mut app = App::new().unwrap();
        // A short screen: the palette covers the input box, its labels included
        let size = |app: &mut App| screen(app, 80, 14);
        size(&mut app);
        // The palette's right side, over the end of the label
        let label = Position::new(77, 9);
        assert!(app.model_label.contains(label));
        typed(&mut app, "/");
        let rows = size(&mut app);
        assert!(rows[13].starts_with("╰─╰"), "{rows:#?}");
        assert!(app.model_label.contains(label) && app.command_popup.contains(label));
        mouse(&mut app, MouseEventKind::Moved, label.x, label.y);
        assert_eq!(app.pointer, Pointer::Arrow);
        click(&mut app, label.x, label.y);
        assert!(app.page.is_none());
        // The input box's top border can't be dragged through it
        let border = Position::new(6, 9);
        assert!(app.input.on_top_border(border) && app.command_popup.contains(border));
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 6, 9);
        assert!(!app.input.is_resizing());
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 3, 13);
        // Beside the palette the border works as before, and a drag goes on over the palette
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 0, 9);
        assert!(app.input.is_resizing());
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 10, 7);
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 10, 7);
        assert!(!app.input.is_resizing());
        assert_eq!(app.input.height(80, 20), 7);
        assert!(app.page.is_none() && app.input.command_line() == Some("/"));
    }

    #[test]
    fn a_selection_that_reaches_the_palette_still_ends() {
        let mut app = App::new().unwrap();
        for i in 0..30 {
            app.messages
                .push_local(Role::Assistant, format!("line {i} of the text"));
        }
        typed(&mut app, "/");
        screen(&mut app, 80, 24);
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), 1, 0);
        assert!(app.messages.is_selecting());
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), 10, 6);
        // Inside the text area: no auto-scroll
        assert!(app.messages.next_tick().is_none());
        mouse(&mut app, MouseEventKind::Up(MouseButton::Left), 10, 6);
        assert!(!app.messages.is_selecting());
        // It wasn't a click on the palette's row
        assert_eq!(app.input.command_line(), Some("/"));
        // The wheel over the palette doesn't scroll the messages behind it, beside it it does
        let first = screen(&mut app, 80, 24)[0].clone();
        mouse(&mut app, MouseEventKind::ScrollUp, 10, 6);
        assert_eq!(screen(&mut app, 80, 24)[0], first);
        mouse(&mut app, MouseEventKind::ScrollUp, 0, 0);
        assert_ne!(screen(&mut app, 80, 24)[0], first);
    }

    #[test]
    fn arrows_move_the_selection_ahead_of_the_history() {
        let mut app = App::new().unwrap();
        app.inputs.record("older");
        typed(&mut app, "/");
        // Up from the first wraps to the last; the input box keeps its text
        key(&mut app, KeyCode::Up);
        assert_eq!(popup_selected(&mut app), "capy  update");
        key(&mut app, KeyCode::Down);
        assert_eq!(popup_selected(&mut app), "thread  new");
        ctrl(&mut app, 'n');
        assert_eq!(popup_selected(&mut app), "thread  resume");
        ctrl(&mut app, 'p');
        ctrl(&mut app, 'p');
        assert_eq!(popup_selected(&mut app), "capy  update");
        assert_eq!(app.input.command_line(), Some("/"));
        // A recalled command isn't offered: Up and Down keep going through the history
        let mut app = App::new().unwrap();
        app.inputs.record("older");
        app.inputs.record("/config");
        key(&mut app, KeyCode::Up);
        assert!(popup_rows(&mut app).is_empty());
        key(&mut app, KeyCode::Up);
        assert!(screen(&mut app, 80, 24)[20].starts_with("│ older "));
    }

    #[test]
    fn tab_chooses_a_command_like_enter() {
        for (line, title) in [("/mo", "Model"), ("/ef", "Effort"), ("/con", "Config")] {
            let mut app = App::new().unwrap();
            typed(&mut app, line);
            key(&mut app, KeyCode::Tab);
            assert_eq!(page(&mut app).as_deref(), Some(title));
            // The command's name isn't filled in
            assert_eq!(draft(&app), line);
        }
    }

    #[test]
    fn effort_page_uses_supported_levels_and_the_session_choice() {
        let (mut app, _dir) = app_with_plain_model();
        typed(&mut app, "/effort");
        key(&mut app, KeyCode::Enter);
        assert_eq!(note(&mut app), "✗ plain has no effort setting");
        assert_eq!(page(&mut app), None);
        ctrl(&mut app, 'u');

        use_model(&mut app, "anthropic/claude-opus-5-5");
        typed(&mut app, "/effort");
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app).as_deref(), Some("Effort"));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.toast.text(), Some("Effort: xhigh"));
        assert_eq!(registry_effort(&app), Some("high"));
        typed(&mut app, "/effort");
        key(&mut app, KeyCode::Enter);
        assert_eq!(on_bar(&mut app), "●  xhigh");
        assert!(app.client.history().is_empty() && app.running.is_none());
    }

    #[test]
    fn enter_runs_the_selection() {
        let mut app = App::new().unwrap();
        typed(&mut app, "/con");
        key(&mut app, KeyCode::Enter);
        let text = screen(&mut app, 140, 50).join("\n");
        assert!(text.contains("Startup model"), "{text}");
        assert!(app.client.history().is_empty() && app.running.is_none());
        // It went into the input history as typed by hand would
        assert_eq!(
            app.inputs.entries().last().map(String::as_str),
            Some("/config")
        );
        key(&mut app, KeyCode::Esc);
        ctrl(&mut app, 'u');
        // A command that takes arguments runs without: /model opens its page
        typed(&mut app, "/mo");
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app).as_deref(), Some("Model"));
        key(&mut app, KeyCode::Esc);
        ctrl(&mut app, 'u');
        // Arguments typed by hand still run "/model <name>"
        send(&mut app, "/model deepseek/deepseek-v4-pro");
        assert_eq!(app.model.name(), "deepseek/deepseek-v4-pro");
        // Nothing matches: the popup is closed and Enter sends as today
        send(&mut app, "/model nope/nope");
        assert!(
            screen(&mut app, 80, 24)
                .join("\n")
                .contains("No model named")
        );
        // Shift+Enter still inserts a newline
        typed(&mut app, "/con");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.input.command_line(), None);
    }

    #[test]
    fn the_popup_closes_once_arguments_start() {
        for line in ["/model ", "/model SON", "/effort m", "/config "] {
            let mut app = App::new().unwrap();
            typed(&mut app, line);
            assert!(popup_rows(&mut app).is_empty(), "{line}");
        }
        // Enter then sends the line as typed
        let mut app = App::new().unwrap();
        typed(&mut app, "/model anthropic/claude-sonnet-5-5");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.model.name(), "anthropic/claude-sonnet-5-5");
    }

    #[test]
    fn esc_closes_the_popup_and_empties_the_box() {
        let mut app = App::new().unwrap();
        typed(&mut app, "/m");
        key(&mut app, KeyCode::Esc);
        assert!(popup_rows(&mut app).is_empty());
        assert_eq!(draft(&app), "");
        // "/" opens it anew
        typed(&mut app, "/mo");
        assert_eq!(popup_rows(&mut app), ["agent  model"]);
        // During a reply, the first Esc closes the popup, the second cancels as before
        let _tx = start_turn(&mut app);
        key(&mut app, KeyCode::Esc);
        assert!(app.running.is_some());
        key(&mut app, KeyCode::Esc);
        assert!(app.running.is_none());
    }

    /// The input box's text rows on an 80×30 screen, without its borders
    fn in_box(app: &mut App) -> Vec<String> {
        let rows = screen(app, 80, 30);
        let top = rows.iter().rposition(|row| row.starts_with('╭')).unwrap();
        let inside = |row: &String| row.trim_matches('│').trim().to_string();
        rows[top + 1..29].iter().map(inside).collect()
    }

    #[test]
    fn a_draft_is_hidden_while_the_palette_is_open_and_comes_back_unchanged() {
        let long = "one\ntwo\nthree\nfour\nfive";
        let shown = ["one", "two", "three", "four", "five"];
        let blank = [""; 5];
        let mut app = App::new().unwrap();
        app.on_paste(long.into());
        key(&mut app, KeyCode::Up);
        key(&mut app, KeyCode::Left);
        let before = app.input.draft().cursor;
        assert_eq!(in_box(&mut app), shown);
        // A page that isn't from the list
        click_model_label(&mut app);
        assert_eq!(page(&mut app).as_deref(), Some("Model"));
        assert_eq!(in_box(&mut app), blank);
        let rows = screen(&mut app, 80, 30);
        assert!(
            rows.iter().any(|row| row.contains("deepseek flash")),
            "{rows:#?}"
        );
        typed(&mut app, "claude");
        app.on_paste("nope".into());
        // The wheel over the box moves nothing in it
        mouse(&mut app, MouseEventKind::ScrollUp, 0, 24);
        assert_eq!(in_box(&mut app), blank);
        key(&mut app, KeyCode::Esc);
        assert_eq!(in_box(&mut app), shown);
        assert_eq!(
            (draft(&app).as_str(), app.input.draft().cursor),
            (long, before)
        );
        // The question before quitting
        app.quitting = Some(Picker::quit("x".into(), "y".into()));
        assert_eq!(in_box(&mut app), blank);
        key(&mut app, KeyCode::Esc);
        assert_eq!(in_box(&mut app), shown);

        // In front of a word it's a filter, and the word is still a draft
        for close in [KeyCode::Esc, KeyCode::Backspace] {
            let mut app = App::new().unwrap();
            typed(&mut app, "mode");
            key(&mut app, KeyCode::Home);
            typed(&mut app, "/");
            assert_eq!(popup_rows(&mut app), ["agent  model"]);
            assert_eq!(in_box(&mut app), [""; 3]);
            key(&mut app, close);
            assert!(modal(&mut app).is_empty());
            assert_eq!(
                (draft(&app).as_str(), app.input.draft().cursor),
                ("mode", (0, 0))
            );
        }
        let mut app = App::new().unwrap();
        typed(&mut app, "mode");
        key(&mut app, KeyCode::Home);
        typed(&mut app, "/");
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app).as_deref(), Some("Model"));
        key(&mut app, KeyCode::Enter);
        assert_eq!(draft(&app), "mode");
    }

    #[test]
    fn nothing_typed_in_the_palette_is_left_in_the_box() {
        // Every way to delete the "/", and keys that would leave the filter
        let ctrl_key = |c| KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL);
        let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let open = |below: &str| {
            let mut app = App::new().unwrap();
            app.on_paste(format!("\n{below}"));
            key(&mut app, KeyCode::Up);
            typed(&mut app, "/mo");
            app
        };
        for keys in [
            vec![plain(KeyCode::Esc)],
            vec![plain(KeyCode::Backspace); 3],
            vec![ctrl_key('u')],
            vec![plain(KeyCode::Left), ctrl_key('u')],
            vec![plain(KeyCode::Home), plain(KeyCode::Backspace)],
        ] {
            let mut app = open("draft");
            assert!(!modal(&mut app).is_empty());
            for key in &keys {
                app.on_key(*key);
            }
            assert!(modal(&mut app).is_empty(), "{keys:?}");
            let left = app.input.draft();
            assert_eq!(
                (left.text.as_str(), left.cursor),
                ("\ndraft", (0, 0)),
                "{keys:?}"
            );
        }
        for key in [
            plain(KeyCode::Right),
            plain(KeyCode::Delete),
            plain(KeyCode::End),
            ctrl_key('k'),
        ] {
            let mut app = open("draft");
            app.on_key(key);
            assert_eq!(draft(&app), "/mo\ndraft", "{key:?}");
            assert_eq!(popup_rows(&mut app), ["agent  model"], "{key:?}");
        }
        // Home goes to the start of the filter, not in front of its "/"
        let mut app = open("draft");
        key(&mut app, KeyCode::Home);
        typed(&mut app, "x");
        app.on_paste("y".into());
        assert_eq!(draft(&app), "/xymo\ndraft");
    }

    #[test]
    fn text_that_is_no_command_moves_to_the_box() {
        let mut app = App::new().unwrap();
        typed(&mut app, "/e");
        assert_eq!(in_box(&mut app), [""; 3]);
        typed(&mut app, "tc/hosts is wrong");
        assert!(modal(&mut app).is_empty());
        assert_eq!(in_box(&mut app)[0], "/etc/hosts is wrong");
        // Pasted, over several lines
        let mut app = App::new().unwrap();
        typed(&mut app, "/");
        app.on_paste("etc/hosts\nis wrong".into());
        assert!(modal(&mut app).is_empty());
        assert_eq!(in_box(&mut app)[..2], ["/etc/hosts", "is wrong"]);
        // Shortened until it could be a command, it's a filter again; Esc still leaves nothing
        let mut app = App::new().unwrap();
        typed(&mut app, "/modx");
        assert_eq!(in_box(&mut app)[0], "/modx");
        key(&mut app, KeyCode::Backspace);
        assert_eq!(in_box(&mut app)[0], "");
        key(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app), "");
        // Lines that came with the "/" are no draft from before it: Esc keeps all of it
        let mut app = App::new().unwrap();
        app.on_paste("/mod\nand more".into());
        key(&mut app, KeyCode::Up);
        assert!(!modal(&mut app).is_empty());
        key(&mut app, KeyCode::Esc);
        assert!(modal(&mut app).is_empty());
        assert_eq!(in_box(&mut app)[..2], ["/mod", "and more"]);
        // Too small for the palette: the text is all there is to see
        let mut app = App::new().unwrap();
        typed(&mut app, "/mo");
        let rows = screen(&mut app, 9, 12);
        assert!(rows.iter().any(|row| row.contains("/mo")), "{rows:#?}");
    }

    #[test]
    fn a_message_that_comes_back_behind_the_palette_leaves_the_filter() {
        let mut app = App::new().unwrap();
        app.on_paste("\ndraft".into());
        key(&mut app, KeyCode::Up);
        typed(&mut app, "/mo");
        app.taken("not sent".into(), Vec::new());
        assert_eq!(popup_rows(&mut app), ["agent  model"]);
        assert!(in_box(&mut app).iter().all(String::is_empty));
        // Also behind a page
        key(&mut app, KeyCode::Enter);
        app.taken("nor this".into(), Vec::new());
        key(&mut app, KeyCode::Esc);
        assert_eq!(popup_rows(&mut app), ["agent  model"]);
        key(&mut app, KeyCode::Esc);
        assert_eq!(draft(&app), "nor this\nnot sent\n\ndraft");
    }

    #[test]
    fn a_text_page_is_larger_than_the_command_list() {
        let mut app = App::new().unwrap();
        let box_of = |app: &mut App, width, height| {
            let rows = screen(app, width, height);
            let top = row_of(&rows, " Command Palette");
            let row: Vec<char> = rows[usize::from(top)].chars().collect();
            let left = row.iter().position(|&c| c == '╭').unwrap();
            let right = row.iter().rposition(|&c| c == '╮').unwrap();
            let end = |row: &String| row.chars().nth(left) == Some('╰');
            (left, right, top, rows.iter().position(end).unwrap())
        };
        typed(&mut app, "/con");
        let list = box_of(&mut app, 120, 40);
        key(&mut app, KeyCode::Enter);
        let (left, right, top, bottom) = box_of(&mut app, 120, 40);
        assert_eq!((left, right), (3, 116));
        // With the same centre, give or take the odd row
        let middle = |top: u16, bottom: usize| usize::from(top) + bottom;
        assert!(middle(top, bottom).abs_diff(middle(list.2, list.3)) <= 1);
        // On a tall terminal too, and with messages that wait above the input box
        app.queue = vec![WaitingMessage {
            id: 1,
            mode: WaitMode::Queue,
            shown: "later".into(),
            held: false,
        }];
        let (_, _, top, bottom) = box_of(&mut app, 190, 65);
        key(&mut app, KeyCode::Esc);
        let tall = box_of(&mut app, 190, 65);
        assert!(middle(top, bottom).abs_diff(middle(tall.2, tall.3)) <= 1);
        // The 60 rows above the input box
        assert!(middle(tall.2, tall.3).abs_diff(59) <= 1, "{tall:?}");
        app.queue.clear();
        // The list is where it was
        assert_eq!(box_of(&mut app, 120, 40), list);
        // And a page to choose from is as large as it
        for _ in 0..3 {
            key(&mut app, KeyCode::Backspace);
        }
        typed(&mut app, "mod");
        key(&mut app, KeyCode::Enter);
        assert_eq!(box_of(&mut app, 120, 40), list);
    }

    #[test]
    fn no_popup_off_the_start_or_with_a_panel_up() {
        let mut app = App::new().unwrap();
        typed(&mut app, " /m");
        assert!(popup_rows(&mut app).is_empty());
        let mut app = App::new().unwrap();
        typed(&mut app, "see /m");
        assert!(popup_rows(&mut app).is_empty());
        // The cursor on a later line
        let mut app = App::new().unwrap();
        typed(&mut app, "/m");
        app.on_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert!(popup_rows(&mut app).is_empty());
        key(&mut app, KeyCode::Up);
        assert_eq!(
            popup_rows(&mut app),
            [
                "agent  model",
                "agent  mcp",
                "thread  resume",
                "thread  compact"
            ]
        );

        // Behind a page the list isn't there for the mouse
        let mut app = App::new().unwrap();
        typed(&mut app, "/");
        app.open_models().unwrap();
        assert_eq!(page(&mut app).as_deref(), Some("Model"));
        assert!(!app.command_popup.contains(Position::new(3, 10)));

        // During approval: keys go to the panel and the popup isn't drawn
        let mut app = App::new().unwrap();
        typed(&mut app, "/");
        let tx = start_turn(&mut app);
        let _answer = ask(&mut app, &tx, "bash");
        let rows = screen(&mut app, 80, 24);
        assert!(
            !rows.iter().any(|row| row.contains("Command Palette")),
            "{rows:#?}"
        );
        assert!(rows.iter().any(|row| row.contains("Approval needed")));
    }

    #[test]
    fn clicking_a_row_runs_it() {
        let mut app = App::new().unwrap();
        // Few enough to see all of them
        typed(&mut app, "/c");
        let config = popup_row_of(&mut app, "config");
        let last = popup_row_of(&mut app, "update");
        mouse(&mut app, MouseEventKind::Moved, 6, config);
        assert_eq!(app.pointer, Pointer::Hand);
        assert_eq!(popup_selected(&mut app), "capy  config");
        // The border is the popup's too: an arrow, and it doesn't start a selection in the message area
        mouse(&mut app, MouseEventKind::Moved, 6, last + 1);
        let border = row_of(&screen(&mut app, 80, 24), " Command Palette ");
        mouse(&mut app, MouseEventKind::Moved, 6, border);
        assert_eq!(app.pointer, Pointer::Arrow);
        // A command runs
        click(&mut app, 6, config);
        assert!(
            screen(&mut app, 140, 50)
                .join("\n")
                .contains("Startup model")
        );
        assert_ne!(app.pointer, Pointer::Hand);
        key(&mut app, KeyCode::Esc);
        ctrl(&mut app, 'u');
        typed(&mut app, "/");
        let model = popup_row_of(&mut app, "model");
        click(&mut app, 6, model);
        // The release that opened it didn't also choose the row now under the mouse
        assert_eq!(page(&mut app).as_deref(), Some("Model"));
        assert_eq!(app.model.name(), "deepseek/deepseek-flash");
    }

    fn send_usage(tx: &UnboundedSender<AgentEvent>, usage: Usage) {
        tx.send(AgentEvent::Stream(StreamEvent::Usage(usage)))
            .unwrap();
    }

    /// Top border row of the input box (24 rows tall, 5-row input box -> row 19)
    fn input_top_row(app: &mut App, width: u16) -> String {
        screen(app, width, 24)[19].clone()
    }

    #[test]
    fn usage_accumulates_across_requests_turns_cancels_and_models() {
        let mut app = App::new().unwrap();
        app.usage_meter.view = UsageView::Tokens;
        // Empty session shows nothing but the model on the top border
        let row = input_top_row(&mut app, 80);
        assert!(
            row.ends_with("── deepseek flash high ─╮") && !row.contains("tokens"),
            "{row}"
        );

        // Turn 1 on Opus: two requests (initial + tool loop), updating live before Done
        use_model(&mut app, "anthropic/claude-opus-5-5");
        let tx = start_turn(&mut app);
        tx.send(AgentEvent::RequestStart).unwrap();
        send_usage(
            &tx,
            Usage {
                input: 1_000,
                cache_write: 10_000,
                cache_read: 0,
                output: 1,
            },
        );
        assert!(pump(&mut app));
        // Live update while the request is still shown on the left
        let row = input_top_row(&mut app, 80);
        assert!(row.contains("waiting"), "{row}");
        assert!(row.ends_with("─ 11.0k tokens ─ opus 5.5 high ─╮"), "{row}");

        // Output delta arrives, then a second request in the same turn
        send_usage(
            &tx,
            Usage {
                output: 999,
                ..Usage::default()
            },
        );
        tx.send(AgentEvent::RequestStart).unwrap();
        send_usage(
            &tx,
            Usage {
                input: 200,
                cache_read: 35_000,
                output: 1_000,
                ..Usage::default()
            },
        );
        tx.send(AgentEvent::Done).unwrap();
        assert!(pump(&mut app));
        assert_eq!(app.usage.len(), 1);
        assert_eq!(
            app.usage[0].1,
            Usage {
                input: 1_200,
                output: 2_000,
                cache_read: 35_000,
                cache_write: 10_000,
            }
        );
        assert!(input_top_row(&mut app, 80).ends_with("─ 48.2k tokens ─ opus 5.5 high ─╮"));

        // Turn 2 on DeepSeek Flash, cancelled after usage arrived: still counted
        use_model(&mut app, "deepseek/deepseek-flash");
        let tx = start_turn(&mut app);
        tx.send(AgentEvent::RequestStart).unwrap();
        send_usage(
            &tx,
            Usage {
                input: 500,
                cache_read: 1_000,
                output: 300,
                cache_write: 0,
            },
        );
        // Cancel before receive_events(): cancel drains pending usage from the channel
        app.cancel();
        assert_eq!(app.usage.len(), 2);
        assert_eq!(app.usage[1].0.id, "deepseek-flash");
        assert_eq!(
            app.usage[1].1,
            Usage {
                input: 500,
                output: 300,
                cache_read: 1_000,
                cache_write: 0,
            }
        );
        // 48,200 + 1,800 = 50,000 -> 50.0k tokens
        assert!(input_top_row(&mut app, 80).ends_with("─ 50.0k tokens ─ deepseek flash high ─╮"));
    }

    #[test]
    fn usage_meter_click_hover_pointer_and_hiding() {
        let mut app = App::new().unwrap();
        use_model(&mut app, "anthropic/claude-opus-5-5");
        let tx = start_turn(&mut app);
        send_usage(
            &tx,
            Usage {
                input: 10_000,
                cache_write: 20_000,
                cache_read: 50_000,
                output: 13_500,
            },
        );
        tx.send(AgentEvent::Done).unwrap();
        pump(&mut app);

        // The cost left of the model, on the top-right of the input box (row 19)
        let rows = screen(&mut app, 80, 24);
        assert!(
            rows[19].ends_with("─ $0.42 ─ opus 5.5 high ─╮"),
            "{}",
            rows[19]
        );
        let meter_col = rows[19][..rows[19].find("$0.42").unwrap()].chars().count() as u16;

        // Hover over the meter shows the hand pointer (not vertical resize) and the tooltip
        mouse(&mut app, MouseEventKind::Moved, meter_col, 19);
        assert_eq!(app.pointer, Pointer::Hand);
        let hovered = screen(&mut app, 80, 24);
        let joined = hovered.join("\n");
        assert!(joined.contains("Session usage"), "{joined}");
        assert!(joined.contains("input"), "{joined}");
        assert!(joined.contains("cache write"), "{joined}");
        assert!(joined.contains("cache read"), "{joined}");
        assert!(joined.contains("output"), "{joined}");
        assert!(joined.contains("estimated from list prices"), "{joined}");
        assert!(joined.contains("$0.42"), "{joined}");

        // Hovering elsewhere on the top border switches back to vertical resize and hides the tooltip
        mouse(&mut app, MouseEventKind::Moved, 10, 19);
        assert_eq!(app.pointer, Pointer::ResizeVertical);
        let unhovered = screen(&mut app, 80, 24).join("\n");
        assert!(!unhovered.contains("Session usage"), "{unhovered}");

        // Click on the meter toggles to tokens and does not start resizing
        click(&mut app, meter_col, 19);
        assert!(!app.input.is_resizing());
        let token_rows = screen(&mut app, 80, 24);
        let tokens = "─ 93.5k tokens ─ opus 5.5 high ─╮";
        assert!(token_rows[19].ends_with(tokens), "{}", token_rows[19]);

        // Approval hides the meter (and clears mouse hit area); ending approval keeps the tokens view
        let tx = start_turn(&mut app);
        let _answer = ask(&mut app, &tx, "bash");
        let approval_screen = screen(&mut app, 80, 24).join("\n");
        assert!(!approval_screen.contains("93.5k"), "{approval_screen}");
        assert!(!app.usage_meter.contains(Position::new(meter_col, 19)));
        app.answer(Choice::Deny);
        tx.send(AgentEvent::Done).unwrap();
        pump(&mut app);
        assert!(input_top_row(&mut app, 80).ends_with(tokens));
    }

    #[test]
    fn usage_meter_hides_at_narrow_widths_without_overlapping_thinking() {
        let mut app = App::new().unwrap();
        use_model(&mut app, "anthropic/claude-opus-5-5");
        let tx = start_turn(&mut app);
        tx.send(AgentEvent::RequestStart).unwrap();
        send_usage(
            &tx,
            Usage {
                input: 48_200,
                ..Usage::default()
            },
        );
        pump(&mut app);

        // Wide enough for the status, the cost and the model with at least one border cell between them
        let wide = input_top_row(&mut app, 80);
        assert!(wide.contains("waiting"), "{wide}");
        assert!(wide.ends_with("─ $0.19 ─ opus 5.5 high ─╮"), "{wide}");

        // Narrower than all of them: the status stays, the cost hides cleanly, then the model
        let narrow = input_top_row(&mut app, 45);
        assert!(narrow.contains("waiting"), "{narrow}");
        assert!(
            !narrow.contains("$0.19") && narrow.contains(" opus 5.5 "),
            "{narrow}"
        );
        assert!(narrow.starts_with('╭') && narrow.ends_with('╮'), "{narrow}");

        // Sweep all narrow widths with and without the status: corners never break and labels never touch
        for width in 4..=80 {
            let row = input_top_row(&mut app, width);
            let chars: Vec<char> = row.chars().collect();
            assert_eq!(chars[0], '╭', "{width}: {row}");
            assert_eq!(chars[chars.len() - 1], '╮', "{width}: {row}");
            for label in [" $0.19", " opus"] {
                if let (Some(cancel), Some(at)) = (row.find("cancel "), row.find(label)) {
                    assert!(cancel + "cancel ".len() < at, "{width}: {row}");
                }
            }
        }
        tx.send(AgentEvent::Done).unwrap();
        pump(&mut app);
        // Without the status, " $0.19 " and " opus 5.5 high " (7 + 15 cells and one between) need 27 columns
        assert!(!input_top_row(&mut app, 26).contains("$0.19"));
        assert_eq!(input_top_row(&mut app, 27), "╭─ $0.19 ─ opus 5.5 high ─╮");
    }

    #[test]
    fn capture_80_col_views() {
        let mut app = App::new().unwrap();
        use_model(&mut app, "anthropic/claude-opus-5-5");
        let tx = start_turn(&mut app);
        send_usage(
            &tx,
            Usage {
                input: 10_000,
                cache_write: 20_000,
                cache_read: 50_000,
                output: 13_500,
            },
        );
        tx.send(AgentEvent::Done).unwrap();
        pump(&mut app);

        let cost_screen = screen(&mut app, 80, 24);
        assert!(cost_screen[19].ends_with("─ $0.42 ─ opus 5.5 high ─╮"));

        let meter_col = cost_screen[19][..cost_screen[19].find("$0.42").unwrap()]
            .chars()
            .count() as u16;
        mouse(&mut app, MouseEventKind::Moved, meter_col, 19);
        let tooltip_screen = screen(&mut app, 80, 24);
        assert!(tooltip_screen.iter().any(|r| r.contains("Session usage")));

        // Move off, click to switch to tokens
        click(&mut app, meter_col, 19);
        mouse(&mut app, MouseEventKind::Moved, 5, 5);
        let tokens_screen = screen(&mut app, 80, 24);
        assert!(tokens_screen[19].ends_with("─ 93.5k tokens ─ opus 5.5 high ─╮"));

        if std::env::var_os("CAPY_PRINT_CAPTURES").is_some() {
            println!("=== TOKENS VIEW (80x24) ===");
            for row in &tokens_screen[17..] {
                println!("{row}");
            }
            println!("=== COST VIEW (80x24) ===");
            for row in &cost_screen[17..] {
                println!("{row}");
            }
            println!("=== TOOLTIP VIEW (80x24) ===");
            for row in &tooltip_screen[8..] {
                println!("{row}");
            }
        }
    }

    #[test]
    fn command_popup_wins_over_usage_tooltip() {
        let mut app = App::new().unwrap();
        app.usage_meter.view = UsageView::Tokens;
        use_model(&mut app, "anthropic/claude-opus-5-5");
        let tx = start_turn(&mut app);
        send_usage(
            &tx,
            Usage {
                input: 10_000,
                output: 2_000,
                ..Usage::default()
            },
        );
        tx.send(AgentEvent::Done).unwrap();
        pump(&mut app);

        // Hover the usage meter so its tooltip shows
        let rows = screen(&mut app, 80, 24);
        let meter_col = rows[19][..rows[19].find("12.0k").unwrap()].chars().count() as u16;
        mouse(&mut app, MouseEventKind::Moved, meter_col, 19);
        assert!(
            screen(&mut app, 80, 24)
                .join("\n")
                .contains("Session usage")
        );

        // Opening the slash-command popup suppresses the usage tooltip while keeping the meter on the border
        typed(&mut app, "/");
        let with_popup = screen(&mut app, 80, 24);
        let text = with_popup.join("\n");
        assert!(text.contains("Command Palette"), "{text}");
        assert!(!text.contains("Session usage"), "{text}");
        assert!(with_popup[19].contains("─ 12.0k tokens ─"), "{text}");

        // Dismissing the popup lets the hovered tooltip show again
        key(&mut app, KeyCode::Esc);
        assert!(
            screen(&mut app, 80, 24)
                .join("\n")
                .contains("Session usage")
        );
    }

    fn app_with_temp_skills() -> (App, tempfile::TempDir, tempfile::TempDir) {
        let workspace = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let project_skill = workspace.path().join(".capy/skills/review");
        std::fs::create_dir_all(&project_skill).unwrap();
        std::fs::write(
            project_skill.join("SKILL.md"),
            "---\nname: review\ndescription: Review code for bugs and edge cases.\n---\n# Review\nRun `scripts/check.sh`.\n",
        )
        .unwrap();
        // A shadowed duplicate in ~/.claude/skills should not trigger a startup warning,
        // and should appear in /skills instead
        let shadowed_skill = home.path().join(".claude/skills/review");
        std::fs::create_dir_all(&shadowed_skill).unwrap();
        std::fs::write(
            shadowed_skill.join("SKILL.md"),
            "---\nname: review\ndescription: User copy shadowed by project.\n---\nBody\n",
        )
        .unwrap();
        // A broken skill in home produces a single startup warning
        let bad_skill = home.path().join(".capy/skills/broken");
        std::fs::create_dir_all(&bad_skill).unwrap();
        std::fs::write(bad_skill.join("SKILL.md"), "---\nname: broken\n---\n").unwrap();

        let prompt = SessionPrompt::capture_in(workspace.path().to_path_buf()).unwrap();
        let catalog = SkillCatalog::discover(
            prompt.workspace_root(),
            prompt.git_root(),
            Some(&crate::paths::Home::new(home.path().join(".capy"))),
            Some(home.path()),
            true,
        );
        let app = App::with_registry_and_skills(&llm::REGISTRY, prompt, Some(home.path()), catalog)
            .unwrap();
        (app, workspace, home)
    }

    #[test]
    fn skills_appear_in_popup_list_warning_prompt_and_slash_invocation() {
        let (mut app, _workspace, home) = app_with_temp_skills();

        // Startup warning is shown for invalid skills only (not shadowed duplicates) without entering model history
        let startup = screen(&mut app, 140, 40).join("\n");
        assert!(
            startup.contains("Skipped 1 skill issue(s) at startup"),
            "{startup}"
        );
        assert!(!startup.contains("duplicate skill"), "{startup}");
        assert!(app.client.history().is_empty());

        // System prompt includes metadata and absolute path, never the body
        let rendered = app.client.system_prompt();
        assert!(rendered.contains("# Skills"));
        assert!(rendered.contains("<name>review</name>"));
        assert!(rendered.contains("SKILL.md"));
        assert!(!rendered.contains("Run `scripts/check.sh`."));

        // Slash popup lists /review after the built-in commands
        typed(&mut app, "/");
        let rows = popup_rows(&mut app);
        // More than fit
        assert_eq!(rows.last().unwrap(), "agent  skills", "{rows:#?}");
        // Up wraps to the last row; its description is below the list
        key(&mut app, KeyCode::Up);
        let rows = popup_rows(&mut app);
        assert_eq!(rows[rows.len() - 2..], ["capy  update", "skill  review"]);
        let text = screen(&mut app, 80, 24).join("\n");
        assert!(text.contains("Review code for bugs"), "{text}");
        key(&mut app, KeyCode::Esc);
        key(&mut app, KeyCode::Backspace);

        // /skills shows loaded skills with source, path, and shadowed duplicates, adding nothing to the messages
        let before = app.messages.dump();
        send(&mut app, "/skills");
        assert!(app.client.history().is_empty());
        assert_eq!(app.messages.dump(), before);
        // Paths wrap in the box: compare without the breaks
        // How many lines they take depends on the temporary directory
        let rows = modal(&mut app);
        let mut shown: String = String::new();
        for line in &rows[1..rows.len() - 2] {
            shown += line.trim_end_matches(['│', '█']).trim();
        }
        for text in [
            "1 skill loaded",
            "/review",
            "project .capy",
            "also in user ~/.claude",
        ] {
            assert!(shown.contains(text), "{shown}");
        }
        assert!(shown.contains("shadowed"), "{shown}");
        let path = home.path().join(".claude/skills/review/SKILL.md");
        let path = path.display().to_string().replace([' ', '-'], "");
        assert!(shown.replace([' ', '-'], "").contains(&path), "{shown}");
        key(&mut app, KeyCode::Esc);

        // Typing /review with args expands SKILL.md body + folder path into model history
        send(&mut app, "/review src/main.rs");
        app.cancel();
        assert_eq!(app.client.history().len(), 1);
        let history = app.client.history();
        let Message::User(parts) = &history[0] else {
            panic!("expected user message in history");
        };
        let UserContent::Text(sent) = &parts[0] else {
            panic!("expected text content");
        };
        let expected_dir = app
            .client
            .snapshot
            .workspace_root
            .join(".capy/skills/review");
        assert!(sent.contains(&expected_dir.display().to_string()), "{sent}");
        assert!(sent.contains("Run `scripts/check.sh`."), "{sent}");
        assert!(sent.ends_with("src/main.rs"), "{sent}");
        // The screen shows the short command, not the expanded body
        let screen_text = screen(&mut app, 120, 40).join("\n");
        assert!(screen_text.contains("/review src/main.rs"), "{screen_text}");
        assert!(
            !screen_text.contains("Run `scripts/check.sh`."),
            "{screen_text}"
        );
    }

    // ---- threads: replay, /new, /resume ----

    /// An App on a scripted model that really runs the agent, keeping its threads in `store`
    pub(super) fn threaded_app(
        model: &'static llm::Model,
        store: &ThreadStore,
        resume: Option<session::Resume>,
    ) -> App {
        let (prompt, home) = workspace();
        App::start(Start {
            registry: &llm::REGISTRY,
            prompt,
            skills: Some(SkillCatalog::default()),
            home: Some(home),
            store: Some(store.clone()),
            resume,
            notes: Vec::new(),
            model: Some(model),
            manual: false,
        })
        .unwrap()
    }

    pub(super) fn temp_store() -> (tempfile::TempDir, ThreadStore) {
        let dir = tempfile::tempdir().unwrap();
        let store = ThreadStore::new(crate::paths::Home::new(dir.path().join("capy")));
        (dir, store)
    }

    pub(super) fn scripted(lines: &[serde_json::Value]) -> &'static llm::Model {
        let text: Vec<String> = lines.iter().map(|line| line.to_string()).collect();
        Box::leak(Box::new(llm::scripted::model(&text.join("\n")).unwrap()))
    }

    /// Take in the session's events until the running turn is over
    pub(super) fn finish_turn(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while app.running.is_some() {
            assert!(Instant::now() < deadline, "the turn didn't end");
            std::thread::sleep(Duration::from_millis(5));
            app.receive_events();
        }
        app.update_header();
    }

    #[test]
    fn a_reopened_thread_looks_as_it_did_live() {
        let (_dir, store) = temp_store();
        let model = scripted(&[
            serde_json::json!({"events": [
                {"text": "Let me look."},
                {"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": "echo hi"}}},
                {"usage": {"input": 1000, "output": 100}},
            ]}),
            serde_json::json!({"expect": {"tool_results": ["c1"]}, "events": [
                {"text": "It says **hi**."},
                {"usage": {"input": 2000, "output": 50}},
            ]}),
            serde_json::json!({"events": [{"text": "Second answer."}]}),
        ]);
        let mut app = threaded_app(model, &store, None);
        send(&mut app, "what's here?");
        finish_turn(&mut app);
        send(&mut app, "and then?");
        finish_turn(&mut app);
        let live = app.messages.dump();
        let live_screen = screen(&mut app, 100, 30);
        let live_meter = input_top_row(&mut app, 100);
        let Some((id, true)) = app.thread else {
            panic!("no saved thread: {:?}", app.thread);
        };
        assert!(live_screen[1].contains(&id.short()), "{live_screen:#?}");
        assert!(live.iter().any(|m| m.contains("echo hi")), "{live:#?}");
        // Quit as the TUI does
        app.client.close_blocking();
        drop(app);

        let resume = session::open(&store, id).unwrap();
        let mut app = threaded_app(model, &store, Some(resume));
        assert_eq!(app.messages.dump(), live);
        assert_eq!(screen(&mut app, 100, 30), live_screen);
        assert_eq!(input_top_row(&mut app, 100), live_meter);
        assert_eq!(app.thread, Some((id, true)));
        assert!(app.running.is_none());
    }

    #[test]
    fn slash_new_starts_over_and_slash_resume_brings_the_thread_back() {
        let (_dir, store) = temp_store();
        let model = scripted(&[
            serde_json::json!({"events": [{"text": "Hello there."}]}),
            serde_json::json!({"events": [{"pause_ms": 10000}, {"text": "too slow"}]}),
        ]);
        let mut app = threaded_app(model, &store, None);
        // Nothing to resume yet
        send(&mut app, "/resume");
        assert_eq!(page(&mut app).as_deref(), Some("Resume"));
        assert_eq!(modal(&mut app)[3], "no threads in this project yet");
        key(&mut app, KeyCode::Esc);
        assert!(modal(&mut app).is_empty());

        send(&mut app, "say hello");
        finish_turn(&mut app);
        let first = app.messages.dump();
        let (id, _) = app.thread.unwrap();

        send(&mut app, "/new");
        assert_eq!(app.toast.text(), Some("New thread"));
        assert!(app.messages.dump().is_empty());
        assert_eq!(app.thread, None);
        assert!(!screen(&mut app, 100, 30)[1].contains(&id.short()));
        // The old thread was released: it is listed, and not as live
        assert!(!store.is_live(id));

        send(&mut app, "/resume");
        assert_eq!(on_bar(&mut app), "just now   say hello");
        assert!(note(&mut app).starts_with(&format!("{} · ", id.short())));
        key(&mut app, KeyCode::Enter);
        assert_eq!(page(&mut app), None);
        assert_eq!(app.messages.dump(), first);
        assert_eq!(app.thread, Some((id, true)));
        assert_eq!(
            app.toast.text().map(str::to_string),
            Some(format!("Resumed thread {}", id.short()))
        );
        // The current thread is marked, and choosing it again changes nothing
        send(&mut app, "/resume");
        assert_eq!(on_bar(&mut app), "●  just now   say hello");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.toast.text(), Some("Already in this thread"));
        // /resume ID works too
        send(&mut app, &format!("/resume {}", &id.short()[..10]));
        assert_eq!(app.toast.text(), Some("Already in this thread"));
        send(&mut app, "/resume ffff");
        assert!(app.toast.text().unwrap().contains("no thread ffff"));

        // Both are refused while a reply runs
        send(&mut app, "take your time");
        assert!(app.running.is_some());
        for command in ["/new", "/resume"] {
            send(&mut app, command);
            assert_eq!(app.toast.text(), Some("Wait until this reply finishes"));
            assert_eq!(page(&mut app), None);
            assert_eq!(app.thread.map(|(t, _)| t), Some(id));
        }
        key(&mut app, KeyCode::Esc);
        finish_turn(&mut app);
    }

    #[test]
    fn a_thread_another_process_holds_is_refused_by_name() {
        let (_dir, store) = temp_store();
        let model = scripted(&[serde_json::json!({"events": [{"text": "Hi."}]})]);
        let mut owner = threaded_app(model, &store, None);
        send(&mut owner, "mine");
        finish_turn(&mut owner);
        let (id, _) = owner.thread.unwrap();

        let mut other = threaded_app(model, &store, None);
        typed(&mut other, "/res");
        key(&mut other, KeyCode::Enter);
        assert!(note(&mut other).ends_with(" · in use"));
        key(&mut other, KeyCode::Enter);
        // On the page, which stays open
        assert_eq!(
            note(&mut other),
            format!("✗ thread {} is in use by another capy process", id.short())
        );
        assert_eq!(page(&mut other).as_deref(), Some("Resume"));
        assert!(other.toast.text().is_none());
        assert_eq!(other.thread, None);
        // Once it's free, Enter opens it: the palette closes, the text typed for it included
        owner.client.close_blocking();
        drop(owner);
        key(&mut other, KeyCode::Enter);
        assert_eq!(other.thread, Some((id, true)));
        assert!(modal(&mut other).is_empty());
        assert_eq!(draft(&other), "");
    }
}

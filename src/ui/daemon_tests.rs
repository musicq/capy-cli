//! The TUI on a thread that lives elsewhere: Apps connected like to a daemon, each over its own pipe, to one session
//! in this process. (Real daemons are tested in tests/daemon.rs.)

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};
use tokio::task::JoinHandle;

use super::tests::*;
use super::*;
use crate::client::{Dial, Dialling};
use crate::daemon::conn;
use crate::session::{Config, End, Handle, Session};

pub(super) struct Shared {
    runtime: tokio::runtime::Runtime,
    line: Arc<Line>,
    store: ThreadStore,
    model: &'static llm::Model,
    _dir: tempfile::TempDir,
}

/// The way to the session, which the tests can cut
struct Line {
    session: Mutex<Handle>,
    pid: AtomicU32,
    connections: Mutex<Vec<JoinHandle<()>>>,
    cut: AtomicBool,
    runtime: tokio::runtime::Handle,
}

struct Phone(Arc<Line>);

impl Dial for Phone {
    fn dial(&mut self, hello: Hello) -> Dialling<'_> {
        Box::pin(async move {
            while self.0.cut.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            let (ours, theirs) = tokio::io::duplex(1 << 16);
            let options = conn::Options::socket(Duration::from_secs(60), None, None);
            let session = self.0.session.lock().unwrap().clone();
            let serving = self.0.runtime.spawn(conn::serve(theirs, session, options));
            self.0.connections.lock().unwrap().push(serving);
            let connection = client::handshake(ours, &hello)
                .await
                .map_err(|e| e.to_string())?;
            Ok(connection.with_pid(self.0.pid.load(Ordering::SeqCst)))
        })
    }
}

fn config(model: &'static llm::Model, store: &ThreadStore) -> Config {
    let mut config = Config::new(&llm::REGISTRY, workspace().0, SkillCatalog::default());
    config.model = model;
    config.store = Some(store.clone());
    config
}

impl Shared {
    pub(super) fn new(script: &[Value], persist: bool) -> Self {
        let (dir, store) = temp_store();
        let store = store.with_persist(persist);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let model = scripted(script);
        let session = Session::spawn(config(model, &store), runtime.handle());
        Self {
            line: Arc::new(Line {
                session: Mutex::new(session),
                pid: AtomicU32::new(100),
                connections: Mutex::default(),
                cut: AtomicBool::new(false),
                runtime: runtime.handle().clone(),
            }),
            runtime,
            store,
            model,
            _dir: dir,
        }
    }

    pub(super) fn app(&self) -> App {
        self.app_without(&[])
    }

    /// The same, as if the process were a version without these
    pub(super) fn app_without(&self, capabilities: &[&str]) -> App {
        let mut phone = Phone(self.line.clone());
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let client = runtime.block_on(async {
            let mut connection = phone.dial(Hello::tui()).await.unwrap();
            for capability in capabilities {
                connection = connection.without(capability);
            }
            Client::new(connection, Hello::tui(), Some(Box::new(phone)), None)
        });
        App::with_client(
            client,
            Host::Daemon(self.store.clone()),
            runtime,
            Some(workspace().1),
            std::sync::mpsc::channel().1,
        )
    }

    pub(super) fn store(&self) -> &ThreadStore {
        &self.store
    }

    fn session(&self) -> Handle {
        self.line.session.lock().unwrap().clone()
    }

    fn state(&self) -> State {
        self.session().status().borrow().state
    }

    /// The session answers a command first, and says how it is a moment later
    fn waits_until_idle(&self) {
        let deadline = Instant::now() + Duration::from_secs(20);
        while self.state() != State::Idle {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Break every connection, and let nobody back in until mend()
    pub(super) fn cut(&self) {
        self.line.cut.store(true, Ordering::SeqCst);
        for connection in self.line.connections.lock().unwrap().drain(..) {
            connection.abort();
        }
    }

    pub(super) fn mend(&self) {
        self.line.cut.store(false, Ordering::SeqCst);
    }

    /// Another process takes over what the one before left on disk
    fn respawn(&self, thread: Option<ThreadId>) {
        self.session().close_blocking(End::Interrupted);
        let mut config = config(self.model, &self.store);
        config.resume = thread.map(|id| session::open(&self.store, id).unwrap());
        let session = Session::spawn(config, self.runtime.handle());
        *self.line.session.lock().unwrap() = session;
        self.line.pid.fetch_add(1, Ordering::SeqCst);
    }
}

/// Take in events until something is so
pub(super) fn until(app: &mut App, what: &str, done: impl Fn(&mut App) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !done(app) {
        assert!(
            Instant::now() < deadline,
            "waited for {what}:\n{}",
            text(app)
        );
        std::thread::sleep(Duration::from_millis(5));
        app.receive_events();
        app.update_header();
    }
}

pub(super) fn text(app: &mut App) -> String {
    screen(app, 80, 30).join("\n")
}

pub(super) fn shows(app: &mut App, what: &str) {
    until(app, what, |app| text(app).contains(what));
}

/// What quitting says about a thread
pub(super) fn says_goodbye(store: &ThreadStore, id: ThreadId, running: bool) -> Goodbye {
    let command = goodbye::command(store, id, home_dir().as_deref()).unwrap();
    assert!(command.ends_with(&format!("capy -r {}", id.short())));
    Goodbye {
        unsent: false,
        thread: Some(Continue { command, running }),
    }
}

pub(super) fn waits_for(gate: &Path) -> Value {
    json!({"events": [{"text": "Half of it"}, {"wait_for_file": gate}, {"text": " and the rest."}]})
}

#[test]
fn every_window_shows_the_same_turn_also_one_opened_in_the_middle() {
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("go");
    let shared = Shared::new(&[waits_for(&gate)], true);
    let (mut one, mut two) = (shared.app(), shared.app());
    send(&mut one, "tell me");
    for app in [&mut one, &mut two] {
        shows(app, "Half of it");
        assert!(text(app).contains("tell me") && app.running.is_some());
    }
    let mut late = shared.app();
    // Already there when it opens: nothing to wait for
    let first = text(&mut late);
    assert!(
        first.contains("tell me") && first.contains("Half of it"),
        "{first}"
    );
    assert!(late.running.is_some());
    std::fs::write(&gate, "").unwrap();
    for app in [&mut one, &mut two, &mut late] {
        finish_turn(app);
        let text = text(app);
        assert_eq!(text.matches("tell me").count(), 1, "{text}");
        assert_eq!(
            text.matches("Half of it and the rest.").count(),
            1,
            "{text}"
        );
    }
}

#[test]
fn an_approval_is_asked_everywhere_and_one_answer_is_enough() {
    let dir = tempfile::tempdir().unwrap();
    let risky = format!("rm -rf {}", dir.path().join("nothing-here").display());
    let call = json!({"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": risky}}});
    let shared = Shared::new(
        &[
            json!({"events": [call]}),
            json!({"events": [{"text": "Cleaned."}]}),
        ],
        true,
    );
    let (mut one, mut two) = (shared.app(), shared.app());
    send(&mut one, "clean up");
    for app in [&mut one, &mut two] {
        until(app, "the question", |app| app.is_asking());
    }
    let mut late = shared.app();
    assert!(late.is_asking());
    key(&mut late, KeyCode::Char('y'));
    for app in [&mut one, &mut two, &mut late] {
        finish_turn(app);
        assert!(!app.is_asking());
        assert!(text(app).contains("Cleaned."));
    }
}

#[test]
fn quitting_during_a_turn_leaves_it_running() {
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("go");
    let shared = Shared::new(&[waits_for(&gate)], true);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    let (id, _) = app.thread.unwrap();
    assert_eq!(
        app.leave(End::Cancelled),
        Some(says_goodbye(&shared.store, id, true))
    );
    drop(app);
    assert_eq!(shared.state(), State::Running);
    std::fs::write(&gate, "").unwrap();
    let mut back = shared.app();
    finish_turn(&mut back);
    assert!(text(&mut back).contains("Half of it and the rest."));
    assert_eq!(
        back.leave(End::Cancelled),
        Some(says_goodbye(&shared.store, id, false))
    );
}

#[test]
fn quitting_without_a_connection_does_not_say_that_anything_runs() {
    let gates = tempfile::tempdir().unwrap();
    let shared = Shared::new(&[waits_for(&gates.path().join("never"))], true);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    let (id, _) = app.thread.unwrap();
    shared.cut();
    until(&mut app, "the cut", |app| app.link != LinkState::Up);
    // The last thing it heard is that a reply runs
    assert!(app.running.is_some());
    assert_eq!(
        app.leave(End::Cancelled),
        Some(says_goodbye(&shared.store, id, false))
    );

    // The thread was deleted meanwhile: nothing to go on with
    shared.session().close_blocking(End::Interrupted);
    shared.store.remove(id).unwrap();
    assert_eq!(app.leave(End::Cancelled), None);
}

#[test]
fn quitting_cancels_a_turn_nobody_could_come_back_to() {
    let gates = tempfile::tempdir().unwrap();
    let shared = Shared::new(&[waits_for(&gates.path().join("never"))], false);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    assert_eq!(app.leave(End::Cancelled), None);
    shared.waits_until_idle();
}

#[test]
fn a_stopped_thread_is_reported_and_a_message_starts_it_again() {
    let gates = tempfile::tempdir().unwrap();
    let shared = Shared::new(
        &[
            waits_for(&gates.path().join("never")),
            json!({"events": [{"text": "Back again."}]}),
        ],
        true,
    );
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    let (id, _) = app.thread.unwrap();
    shared.session().close_blocking(End::Interrupted);
    shows(&mut app, "The process running this thread has ended");
    assert!(text(&mut app).contains("Send a message to"));
    assert!(app.running.is_none());
    // Said once
    app.receive_events();
    assert_eq!(text(&mut app).matches("has ended").count(), 1);

    shared.respawn(Some(id));
    typed(&mut app, "still there?");
    key(&mut app, KeyCode::Enter);
    shows(&mut app, "Back again.");
    finish_turn(&mut app);
    let screen = text(&mut app);
    assert_eq!(screen.matches("still there?").count(), 1, "{screen}");
    assert_eq!(screen.matches("tell me").count(), 1, "{screen}");
    // It was asked for, so it's no surprise
    assert!(!screen.contains("unexpectedly"), "{screen}");
}

#[test]
fn the_screen_stays_while_the_connection_is_away_and_catches_up() {
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("go");
    let shared = Shared::new(&[waits_for(&gate)], true);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    shared.cut();
    shows(&mut app, "reconnecting…");
    let away = text(&mut app);
    assert!(
        away.contains("tell me") && away.contains("Half of it"),
        "{away}"
    );
    assert!(app.running.is_some());
    // The same turn, the same half of the reply
    shared.mend();
    until(&mut app, "the connection", |app| app.link == LinkState::Up);
    let back = text(&mut app);
    assert_eq!(back.matches("Half of it").count(), 1, "{back}");
    assert!(app.running.is_some() && !back.contains("reconnecting…"));
    // The rest comes while nobody is connected
    shared.cut();
    until(&mut app, "the cut", |app| app.link != LinkState::Up);
    std::fs::write(&gate, "").unwrap();
    shared.waits_until_idle();
    shared.mend();
    finish_turn(&mut app);
    let done = text(&mut app);
    assert_eq!(
        done.matches("Half of it and the rest.").count(),
        1,
        "{done}"
    );
    assert_eq!(done.matches("Half of it").count(), 1, "{done}");
    assert_eq!(done.matches("tell me").count(), 1, "{done}");
}

#[test]
fn a_message_sent_without_a_connection_arrives_once() {
    let shared = Shared::new(&[json!({"events": [{"text": "Got it."}]})], true);
    let mut app = shared.app();
    shared.cut();
    until(&mut app, "the cut", |app| app.link != LinkState::Up);
    typed(&mut app, "hello");
    key(&mut app, KeyCode::Enter);
    assert!(app.sending() && app.input.draft().text.is_empty());
    // One at a time: the next one stays in the input box
    typed(&mut app, "and this");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.input.draft().text, "and this");
    assert!(app.toast.text().unwrap().contains("still waiting"));
    shared.mend();
    shows(&mut app, "Got it.");
    finish_turn(&mut app);
    assert!(!app.sending());
    let screen = text(&mut app);
    assert_eq!(screen.matches("hello").count(), 1, "{screen}");
    assert_eq!(llm::scripted::consumed(shared.model), 1);
}

#[test]
fn quitting_says_so_when_a_message_was_not_sent() {
    let shared = Shared::new(&[], true);
    let mut app = shared.app();
    shared.cut();
    until(&mut app, "the cut", |app| app.link != LinkState::Up);
    typed(&mut app, "hello");
    key(&mut app, KeyCode::Enter);
    let unsent = Goodbye {
        unsent: true,
        thread: None,
    };
    assert_eq!(app.leave(End::Cancelled), Some(unsent));
}

#[test]
fn an_answer_given_without_a_connection_counts() {
    let dir = tempfile::tempdir().unwrap();
    let risky = format!("rm -rf {}", dir.path().join("nothing-here").display());
    let call = json!({"tool_call": {"id": "c1", "name": "bash", "arguments": {"command": risky}}});
    let shared = Shared::new(
        &[
            json!({"events": [call]}),
            json!({"events": [{"text": "Cleaned."}]}),
        ],
        true,
    );
    let mut app = shared.app();
    send(&mut app, "clean up");
    until(&mut app, "the question", |app| app.is_asking());
    // It's still open after a reconnect
    shared.cut();
    until(&mut app, "the cut", |app| app.link != LinkState::Up);
    assert!(app.is_asking());
    shared.mend();
    until(&mut app, "the connection", |app| app.link == LinkState::Up);
    assert!(app.is_asking());
    shared.cut();
    until(&mut app, "the cut", |app| app.link != LinkState::Up);
    key(&mut app, KeyCode::Char('y'));
    shared.mend();
    shows(&mut app, "Cleaned.");
    finish_turn(&mut app);
    assert!(!app.is_asking());
}

#[test]
fn a_crash_in_the_middle_of_a_turn_shows_as_one() {
    let gates = tempfile::tempdir().unwrap();
    let shared = Shared::new(
        &[
            waits_for(&gates.path().join("never")),
            json!({"events": [{"text": "Picked up."}]}),
        ],
        true,
    );
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    let (id, _) = app.thread.unwrap();
    shared.cut();
    shared.respawn(Some(id));
    shared.mend();
    shows(&mut app, "stopped unexpectedly");
    until(&mut app, "the end of the turn", |app| app.running.is_none());
    let screen = text(&mut app);
    assert_eq!(screen.matches("⚠ interrupted").count(), 1, "{screen}");
    assert!(
        screen.contains("Send a message (for example “continue”)"),
        "{screen}"
    );
    assert_eq!(screen.matches("Half of it").count(), 1, "{screen}");
    send(&mut app, "continue");
    finish_turn(&mut app);
    assert!(text(&mut app).contains("Picked up."));
}

#[test]
fn a_crash_before_the_first_message_goes_unnoticed() {
    let shared = Shared::new(&[json!({"events": [{"text": "Hi."}]})], true);
    let mut app = shared.app();
    shared.cut();
    until(&mut app, "the cut", |app| app.link != LinkState::Up);
    shared.respawn(None);
    shared.mend();
    until(&mut app, "the connection", |app| app.link == LinkState::Up);
    assert!(!text(&mut app).contains("unexpectedly"));
    send(&mut app, "hello");
    finish_turn(&mut app);
    assert!(text(&mut app).contains("Hi."));
}

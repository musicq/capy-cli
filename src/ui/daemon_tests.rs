//! The TUI on a thread that lives elsewhere: Apps connected like to a daemon, each over its own pipe, to one session
//! in this process. (Real daemons are tested in tests/daemon.rs.)

use std::path::Path;

use serde_json::{Value, json};

use super::tests::*;
use super::*;
use crate::daemon::conn;
use crate::session::{Config, End, Handle, Session};

struct Shared {
    runtime: tokio::runtime::Runtime,
    session: Handle,
    store: ThreadStore,
    _dir: tempfile::TempDir,
}

impl Shared {
    fn new(script: &[Value], persist: bool) -> Self {
        let (dir, store) = temp_store();
        let store = store.with_persist(persist);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut config = Config::new(
            &llm::REGISTRY,
            SessionPrompt::capture().unwrap(),
            SkillCatalog::default(),
        );
        config.model = scripted(script);
        config.store = Some(store.clone());
        Self {
            session: Session::spawn(config, runtime.handle()),
            runtime,
            store,
            _dir: dir,
        }
    }

    fn app(&self) -> App {
        let (ours, theirs) = tokio::io::duplex(1 << 16);
        let options = conn::Options::socket(Duration::from_secs(60), None);
        self.runtime
            .spawn(conn::serve(theirs, self.session.clone(), options));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let client = runtime
            .block_on(client::connect(ours, Hello::tui(), None))
            .unwrap();
        App::with_client(
            client,
            Host::Daemon(self.store.clone()),
            runtime,
            None,
            std::sync::mpsc::channel().1,
        )
    }

    fn state(&self) -> State {
        self.session.status().borrow().state
    }
}

/// Take in events until something is so
fn until(app: &mut App, what: &str, done: impl Fn(&mut App) -> bool) {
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

fn text(app: &mut App) -> String {
    screen(app, 80, 30).join("\n")
}

fn shows(app: &mut App, what: &str) {
    until(app, what, |app| text(app).contains(what));
}

fn waits_for(gate: &Path) -> Value {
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
        app.leave().unwrap(),
        format!("Thread {} is still running. Reattach: capy -c", id.short())
    );
    drop(app);
    assert_eq!(shared.state(), State::Running);
    std::fs::write(&gate, "").unwrap();
    let mut back = shared.app();
    finish_turn(&mut back);
    assert!(text(&mut back).contains("Half of it and the rest."));
    assert_eq!(
        back.leave().unwrap(),
        format!("Thread {} saved. Continue: capy -c", id.short())
    );
}

#[test]
fn quitting_cancels_a_turn_nobody_could_come_back_to() {
    let gates = tempfile::tempdir().unwrap();
    let shared = Shared::new(&[waits_for(&gates.path().join("never"))], false);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    assert_eq!(app.leave(), None);
    assert_eq!(shared.state(), State::Idle);
}

#[test]
fn a_daemon_that_stops_is_reported_and_the_window_stays_usable() {
    let gates = tempfile::tempdir().unwrap();
    let shared = Shared::new(&[waits_for(&gates.path().join("never"))], true);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    shared.session.close_blocking(End::Interrupted);
    shows(&mut app, "The process running this thread was stopped");
    let (id, _) = app.thread.unwrap();
    let screen = text(&mut app);
    assert!(
        screen.contains(&format!("capy -r {}", id.short())),
        "{screen}"
    );
    assert!(app.running.is_none());
    // Said once, and a message typed now isn't lost without a word
    app.receive_events();
    assert_eq!(text(&mut app).matches("was stopped").count(), 1);
    typed(&mut app, "still there?");
    key(&mut app, KeyCode::Enter);
    assert!(app.running.is_none());
    assert!(
        text(&mut app).contains("still there?") || app.toast.text().is_some(),
        "{}",
        text(&mut app)
    );
    app.leave();
}

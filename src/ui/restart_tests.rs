use std::fs;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEventKind};
use serde_json::json;

use super::super::daemon_tests::{Shared, shows, text, until, waits_for};
use super::super::pointer::Pointer;
use super::super::tests::*;
use super::super::toast::Toast;
use super::super::update::Updates;
use super::*;
use crate::session;
use crate::thread::ThreadStore;
use crate::update::tests::{Server, TestKey, context, stage};
use crate::update::{InstallKind, State};

/// An App of the managed capy 0.3.0 in the store's home, with the news given by the test
fn updating(app: &mut App, store: &ThreadStore) -> mpsc::Sender<Option<Notice>> {
    let ctx = context(
        store.home().root(),
        &Server::start(),
        &TestKey::new(),
        "0.3.0",
    );
    let (tx, rx) = mpsc::channel();
    app.updates = Updates::with_news(ctx, rx);
    tx
}

fn v(version: &str) -> Version {
    Version::parse(version).unwrap()
}

/// 0.4.0 is staged and the App has heard of it
fn with_staged(app: &mut App, store: &ThreadStore) {
    let tx = updating(app, store);
    stage(store.home().root(), "0.4.0");
    tx.send(Some(Notice::Staged(v("0.4.0")))).unwrap();
    assert!(app.receive_updates());
}

/// The column the label starts at, on the last row
fn label_column(app: &mut App) -> u16 {
    let row = bottom_row(app, 100);
    let at = row.find("↑ 0.4.0").unwrap_or_else(|| panic!("{row}"));
    row[..at].chars().count() as u16
}

/// What the exec step was given: the executable, the arguments, and the state file as it was at that moment
struct Execed {
    exe: PathBuf,
    args: Vec<String>,
    file: PathBuf,
    state: Vec<u8>,
    #[cfg(unix)]
    mode: u32,
}

/// Run the exec step of an accepted `/update` with an exec that fails after looking at what it got
fn fake_exec(app: &mut App) -> Execed {
    assert!(app.exit && app.is_restarting(), "{:?}", app.toast.text());
    let mut seen = None;
    app.restart(|exe, args| {
        let args: Vec<String> = args.iter().map(|a| a.to_str().unwrap().into()).collect();
        let file = PathBuf::from(args.last().unwrap());
        seen = Some(Execed {
            exe: exe.into(),
            state: fs::read(&file).unwrap(),
            mode: paths::tests::mode(&file),
            file,
            args,
        });
        io::Error::other("no such luck")
    });
    seen.unwrap()
}

/// The new client: what `capy attach ID --restore-ui FILE` does with those arguments
fn new_client(
    model: &'static crate::llm::Model,
    store: &ThreadStore,
    thread: Option<ThreadId>,
    state: &[u8],
) -> App {
    let resume = thread.map(|id| session::open(store, id).unwrap());
    let mut app = threaded_app(model, store, resume);
    let file = store.home().root().join("state.json");
    fs::create_dir_all(store.home().root()).unwrap();
    fs::write(&file, state).unwrap();
    app.restore_ui(read(&file).unwrap());
    app.update_header();
    app
}

fn answer(lines: usize) -> String {
    (0..lines).map(|i| format!("line {i}\n\n")).collect()
}

#[test]
fn a_click_on_the_label_restarts_and_the_new_client_looks_the_same() {
    let (_dir, store) = temp_store();
    let call = |id: &str, command: &str| json!({"tool_call": {"id": id, "name": "bash", "arguments": {"command": command}}});
    let model = scripted(&[
        json!({"events": [{"text": answer(20)}, {"usage": {"input": 1000, "output": 100}}]}),
        json!({"events": [call("a", "echo one"), call("b", "echo two")]}),
        json!({"events": [{"text": answer(20)}]}),
    ]);
    let mut app = threaded_app(model, &store, None);
    let local = |app: &mut App| app.messages.push_local(Role::Assistant, "a\n\nnote".into());
    local(&mut app);
    send(&mut app, "count");
    finish_turn(&mut app);
    send(&mut app, "run them");
    finish_turn(&mut app);
    local(&mut app);
    let (id, _) = app.thread.unwrap();

    // The state of someone in the middle of something
    typed(&mut app, "look at ");
    app.input.set_draft(Draft {
        text: "look at [image 1]\nplease".into(),
        cursor: (0, 4),
        images: vec![Attachment {
            mime: "image/png",
            data: "aW1n".into(),
            width: 3,
            height: 4,
        }],
        lines: Some(8),
    });
    app.usage_meter.view = UsageView::Cost;
    // Open the run of calls, then its first call, and leave both in view
    app.messages.scroll_up_by(42);
    let rows = screen(&mut app, 100, 40);
    click(&mut app, 4, row_of(&rows, "2 tool calls"));
    let rows = screen(&mut app, 100, 40);
    click(&mut app, 4, row_of(&rows, "echo one"));

    with_staged(&mut app, &store);
    assert_eq!(
        app.toast.text(),
        Some("capy 0.4.0 is ready. Click “↑ 0.4.0” or type /update.")
    );
    app.toast = Toast::default();
    let row = bottom_row_of(&mut app);
    assert!(
        row.contains("scripted-") && row.contains(" ─ ↑ 0.4.0 ─"),
        "{row}"
    );
    let before = screen(&mut app, 100, 40);
    assert!(before.iter().any(|row| row.contains("echo one")));
    let top = app.messages.view().scroll;
    assert!(matches!(
        top,
        super::super::messages::Scroll::Message { .. }
    ));

    let column = before[39].find("↑ 0.4.0").unwrap();
    let column = before[39][..column].chars().count() as u16;
    mouse(&mut app, MouseEventKind::Moved, column, 39);
    assert_eq!(app.pointer, Pointer::Hand);
    click(&mut app, column, 39);
    let execed = fake_exec(&mut app);
    let home = store.home();
    assert_eq!(execed.exe, home.current_link().join("capy"));
    assert_eq!(execed.file, home.ui_state_file(std::process::id()));
    assert_eq!(execed.mode, 0o600);
    assert_eq!(
        execed.args[..3],
        [
            "attach".to_string(),
            id.to_string(),
            "--restore-ui".to_string()
        ]
    );
    app.client.close_blocking();
    drop(app);

    let mut app = new_client(model, &store, Some(id), &execed.state);
    let after = screen(&mut app, 100, 40);
    // All but the last row, where the label was, and the scrollbar: the local notes made the old one longer
    let text = |rows: &[String]| -> Vec<String> {
        rows[..39]
            .iter()
            .map(|row| row.trim_end_matches(['│', '█']).to_string())
            .collect()
    };
    assert_eq!(text(&after), text(&before));
    assert!(!after[39].contains('↑'));
    assert_eq!(app.messages.view().scroll, top);
    let draft = app.input.draft();
    assert_eq!(draft.text, "look at [image 1]\nplease");
    assert_eq!(draft.cursor, (0, 4));
    assert_eq!(draft.images[0].data, "aW1n");
    assert_eq!(draft.lines, Some(8));
    assert!(after.iter().any(|row| row.contains("─ $0.")));
    assert_eq!(app.toast.text(), None);
}

fn bottom_row_of(app: &mut App) -> String {
    screen(app, 100, 40).pop().unwrap()
}

#[test]
fn slash_update_keeps_the_draft_below_it() {
    let (_dir, store) = temp_store();
    let model = scripted(&[]);
    let mut app = threaded_app(model, &store, None);
    let shift_enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT);

    // Nothing staged: it says so, and the draft stays
    let _tx = updating(&mut app, &store);
    app.on_paste("fix the parser".into());
    app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    typed(&mut app, "/update");
    app.on_key(shift_enter);
    key(&mut app, KeyCode::Enter);
    assert!(!app.exit);
    assert_eq!(
        app.toast.text(),
        Some("No update is ready. To look for one now, run `capy update --check`")
    );
    assert_eq!(app.input.draft().text, "fix the parser");
    assert!(app.messages.dump().is_empty() && app.running.is_none());

    // Staged by hand while background checks say nothing: found all the same. From the popup this time
    stage(store.home().root(), "0.4.0");
    app.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
    app.on_key(shift_enter);
    key(&mut app, KeyCode::Up);
    typed(&mut app, "/upd");
    key(&mut app, KeyCode::Enter);
    let execed = fake_exec(&mut app);
    // No message yet, so no thread to resume
    assert_eq!(execed.args[0], "--restore-ui");
    let mut app = new_client(model, &store, None, &execed.state);
    // As it was before the "/"
    assert_eq!(app.input.draft().text, "\nfix the parser");
    assert_eq!(app.input.draft().cursor, (0, 0));
    assert!(app.messages.dump().is_empty());
    assert_eq!(app.thread, None);
    assert!(bottom_row(&mut app, 100).contains("scripted-"));
}

#[test]
fn a_turn_in_a_background_process_goes_on_through_a_restart() {
    let gates = tempfile::tempdir().unwrap();
    let gate = gates.path().join("go");
    let shared = Shared::new(&[waits_for(&gate)], true);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    let (id, _) = app.thread.unwrap();
    with_staged(&mut app, shared.store());
    assert_eq!(
        app.toast.text(),
        Some("capy 0.4.0 is ready. Click “↑ 0.4.0” or type /update.")
    );
    typed(&mut app, "/update");
    key(&mut app, KeyCode::Enter);
    let execed = fake_exec(&mut app);
    assert_eq!(execed.args[..2], ["attach".to_string(), id.to_string()]);
    drop(app);
    let mut app = shared.app();
    let file = shared.store().home().root().join("state.json");
    fs::write(&file, &execed.state).unwrap();
    app.restore_ui(read(&file).unwrap());
    assert!(app.running.is_some() && text(&mut app).contains("Half of it"));
    fs::write(&gate, "").unwrap();
    finish_turn(&mut app);
    assert!(text(&mut app).contains("Half of it and the rest."));
}

#[test]
fn refused_while_an_unsaved_turn_runs_in_a_background_process() {
    let gates = tempfile::tempdir().unwrap();
    let shared = Shared::new(&[waits_for(&gates.path().join("never"))], false);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    with_staged(&mut app, shared.store());
    typed(&mut app, "/update");
    app.toast = Toast::default();
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.toast.text(), None);
    assert_eq!(failure(&mut app), NOT_SAVED);
    assert!(!app.exit);
}

#[test]
fn refused_while_a_background_task_runs_in_this_process() {
    let (_dir, store) = temp_store();
    let call = json!({"id": "c1", "name": "bash", "arguments": {"command": "sleep 60", "background": true}});
    let model = scripted(&[
        json!({"events": [{"tool_call": call}]}),
        json!({"events": [{"text": "It runs."}]}),
        json!({"events": [{"text": "It's over."}]}),
    ]);
    let mut app = threaded_app(model, &store, None);
    send(&mut app, "start it");
    until(&mut app, "the reply", |app| {
        app.running.is_none() && !app.tasks.is_empty()
    });
    with_staged(&mut app, &store);
    typed(&mut app, "/update");
    key(&mut app, KeyCode::Enter);
    assert_eq!(failure(&mut app), TASKS_RUNNING);
    app.client.blocking(Command::TaskStop { id: 1 }).unwrap();
    // The end of a task the user stopped starts no turn
    until(&mut app, "the end of the task", |app| app.tasks.is_empty());
    assert_eq!(app.cannot_restart(), None);
}

#[test]
fn refused_while_a_turn_runs() {
    let (_dir, store) = temp_store();
    let model = scripted(&[json!({"events": [{"pause_ms": 60000}, {"text": "late"}]})]);
    let mut app = threaded_app(model, &store, None);
    send(&mut app, "take your time");
    with_staged(&mut app, &store);
    assert_eq!(
        app.toast.text(),
        Some("capy 0.4.0 is ready. After this turn, click “↑ 0.4.0” or type /update.")
    );
    let column = label_column(&mut app);
    click(&mut app, column, 23);
    assert_eq!(app.toast.text(), Some(TURN_RUNNING));
    app.toast = Toast::default();
    typed(&mut app, "/update");
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.toast.text(), None);
    assert_eq!(failure(&mut app), TURN_RUNNING);
    assert!(!app.exit && !app.is_restarting() && app.running.is_some());
    assert!(!store.home().ui_state_file(std::process::id()).exists());

    // Esc closes the popup, then cancels
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Esc);
    finish_turn(&mut app);
    // From the label with the command list open: its filter doesn't go along
    typed(&mut app, "/mo");
    let column = label_column(&mut app);
    assert_eq!(app.ui_state().draft, "");
    click(&mut app, column, 23);
    assert!(app.exit && app.is_restarting(), "{:?}", app.toast.text());
}

#[test]
fn a_failed_exec_comes_back_to_the_same_app() {
    let (_dir, store) = temp_store();
    let model = scripted(&[
        json!({"events": [{"text": "First."}]}),
        json!({"expect": {"messages": 3}, "events": [{"text": "Second."}]}),
    ]);
    let mut app = threaded_app(model, &store, None);
    send(&mut app, "one");
    finish_turn(&mut app);
    with_staged(&mut app, &store);
    typed(&mut app, "draft");
    let before = app.messages.dump();
    app.update_and_restart().unwrap();
    let execed = fake_exec(&mut app);
    assert!(!app.exit && !app.is_restarting());
    assert_eq!(
        app.toast.text(),
        Some("Couldn't restart into capy 0.4.0: no such luck")
    );
    assert!(!execed.file.exists());
    assert_eq!(app.input.draft().text, "draft");
    assert_eq!(app.messages.dump(), before);
    assert!(bottom_row(&mut app, 100).contains("↑ 0.4.0"));
    // The conversation goes on
    send(&mut app, "two");
    finish_turn(&mut app);
    assert!(app.messages.dump().last().unwrap().contains("Second."));

    // A new version that doesn't start is noticed before the TUI is left
    fs::write(
        store.home().current_link().join("capy"),
        "#!/bin/sh\nexit 1\n",
    )
    .unwrap();
    let error = app.update_and_restart().unwrap_err();
    assert!(!app.exit && !app.is_restarting());
    assert!(
        error.starts_with("Couldn't restart into capy 0.4.0: the new capy says"),
        "{error}"
    );
}

#[test]
fn an_unsaved_conversation_restarts_into_a_new_thread() {
    let (_dir, store) = temp_store();
    let store = store.with_persist(false);
    let model = scripted(&[json!({"events": [{"text": "Hi."}]})]);
    let mut app = threaded_app(model, &store, None);
    send(&mut app, "hello");
    finish_turn(&mut app);
    with_staged(&mut app, &store);
    typed(&mut app, "next");
    app.update_and_restart().unwrap();
    let execed = fake_exec(&mut app);
    assert_eq!(execed.args[0], "--restore-ui");
    let app = new_client(model, &store, None, &execed.state);
    assert_eq!(app.input.draft().text, "next");
    let shown = app.messages.dump();
    assert_eq!(shown.len(), 1);
    assert!(shown[0].contains("wasn't saved"), "{shown:?}");
}

#[test]
fn a_new_thread_keeps_the_model_it_had() {
    let (_dir, store) = temp_store();
    let mut app = threaded_app(scripted(&[]), &store, None);
    let set = Command::SetModel {
        model: "anthropic/claude-opus-5-5".into(),
        effort: Some("max".into()),
        save: false,
    };
    app.request(set).unwrap();
    let state = serde_json::to_vec(&app.ui_state()).unwrap();
    let app = new_client(scripted(&[]), &store, None, &state);
    assert_eq!(app.model.name(), "anthropic/claude-opus-5-5");
    assert_eq!(app.model.effort, Some("max"));
    // Nothing was typed, so there is still no thread
    assert_eq!(app.thread, None);
}

#[test]
fn unusable_state_files_say_why() {
    let (dir, store) = temp_store();
    let app = threaded_app(scripted(&[]), &store, None);
    let file = dir.path().join("ui.json");
    let error = || format!("{:#}", read(&file).unwrap_err());
    assert!(error().contains("No such file"), "{}", error());
    fs::write(&file, "{\"format\": 1").unwrap();
    assert!(error().contains("damaged"), "{}", error());
    let mut state = serde_json::to_value(app.ui_state()).unwrap();
    fs::write(&file, state.to_string()).unwrap();
    assert!(read(&file).is_ok());
    state["pid"] = json!(std::process::id() + 1);
    fs::write(&file, state.to_string()).unwrap();
    assert!(error().contains("another capy process"), "{}", error());
    state["pid"] = json!(std::process::id());
    state["format"] = json!(2);
    fs::write(&file, state.to_string()).unwrap();
    assert!(error().contains("format 2"), "{}", error());
    // A file with only what every version writes, and something from the future
    let small = json!({"format": 1, "pid": std::process::id(), "from": "0.2.0", "new": [1]});
    fs::write(&file, small.to_string()).unwrap();
    assert!(read(&file).is_ok());
    // Only the file an update of this process writes is deleted
    discard(&file);
    assert!(file.exists());
}

#[test]
fn the_label_follows_another_processs_staging() {
    let (_dir, store) = temp_store();
    let mut app = threaded_app(scripted(&[]), &store, None);
    let root = store.home().root().to_path_buf();
    // Checked just now by the other process, so this one makes no request
    let state = State {
        last_check: Some(update::now_secs()),
        ..State::default()
    };
    state.save(&root).unwrap();
    let server = Server::start();
    let ctx = || context(&root, &server, &TestKey::new(), "0.3.0");
    let (tx, rx) = mpsc::channel();
    app.runtime
        .spawn(update::watch(ctx().into(), tx, Duration::from_millis(5)));
    app.updates = Updates::with_news(ctx(), rx);
    let wait = |app: &mut App| {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !app.receive_updates() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
        }
    };
    let quick = app.updates.next_wakeup().unwrap();
    wait(&mut app);
    // The first check has answered: no need to look so often any more
    assert!(app.updates.next_wakeup().unwrap() > quick);
    assert!(!bottom_row(&mut app, 100).contains('↑'));

    stage(&root, "0.4.0");
    wait(&mut app);
    label_column(&mut app);
    // Told once; the label is what stays
    assert!(app.toast.text().unwrap().contains("0.4.0 is ready"));
    assert!(app.messages.dump().is_empty());
    // A newer one replaces it, a rollback takes it away
    stage(&root, "0.5.0");
    wait(&mut app);
    assert!(bottom_row(&mut app, 100).contains("↑ 0.5.0"));
    stage(&root, "0.3.0");
    wait(&mut app);
    assert!(!bottom_row(&mut app, 100).contains('↑'));
    assert_eq!(server.hits(), Vec::<String>::new());
}

#[test]
fn installs_capy_doesnt_manage_only_get_the_hint() {
    let (_dir, store) = temp_store();
    let model = scripted(&[json!({"events": [{"pause_ms": 60000}]})]);
    let mut app = threaded_app(model, &store, None);
    let root = store.home().root();
    // Even with a capy-managed version staged next to it
    stage(root, "0.4.0");
    let mut ctx = context(root, &Server::start(), &TestKey::new(), "0.3.0");
    ctx.kind = InstallKind::Homebrew;
    let hint = app.runtime.block_on(update::background(&ctx));
    let text = "capy 0.4.0 is available: brew upgrade capy";
    assert_eq!(hint, Some(Notice::Hint(text.into())));
    let (tx, rx) = mpsc::channel();
    app.updates = Updates::with_news(ctx, rx);

    // Its line waits for the end of a turn
    send(&mut app, "go");
    let during = app.messages.dump();
    tx.send(hint.clone()).unwrap();
    app.receive_updates();
    assert_eq!(app.toast.text(), Some(text));
    assert_eq!(app.messages.dump(), during);
    key(&mut app, KeyCode::Esc);
    finish_turn(&mut app);
    app.receive_updates();
    assert!(app.messages.dump().last().unwrap().contains(text));
    assert!(!bottom_row(&mut app, 100).contains('↑'));
    // The same news again is no news
    let lines = app.messages.dump();
    tx.send(None).unwrap();
    tx.send(hint).unwrap();
    app.receive_updates();
    assert_eq!(app.messages.dump(), lines);

    typed(&mut app, "/update");
    key(&mut app, KeyCode::Enter);
    assert_eq!(
        note(&mut app),
        "✗ /update can't update this capy: brew upgrade capy"
    );
    assert!(!app.exit);
}

#[test]
fn the_label_gives_way_on_a_narrow_screen() {
    let (_dir, store) = temp_store();
    let mut app = threaded_app(scripted(&[]), &store, None);
    let set = Command::SetModel {
        model: "anthropic/claude-opus-5-5".into(),
        effort: Some("high".into()),
        save: false,
    };
    app.request(set).unwrap();
    with_staged(&mut app, &store);
    assert!(
        bottom_row(&mut app, 80).starts_with("╰─ anthropic/claude-opus-5-5 · high ─ ↑ 0.4.0 ─")
    );
    // The model gets shorter first; then the label goes, and the model has the border to itself again
    assert!(bottom_row(&mut app, 47).starts_with("╰─ claude-opus-5-5 · high ─ ↑ 0.4.0 ─"));
    assert_eq!(bottom_row(&mut app, 21), "╰─ clau… ─ ↑ 0.4.0 ─╯");
    assert_eq!(
        bottom_row(&mut app, 20),
        "╰─ claude-opus-… ──╯".replace("-… ──", "-5… ─")
    );
    for width in 4..=80 {
        let row = bottom_row(&mut app, width);
        assert_eq!(row.chars().count(), usize::from(width), "{row}");
        assert!(row.starts_with('╰') && row.ends_with('╯'), "{width}: {row}");
        assert!(
            !row.contains('↑') || row.contains("↑ 0.4.0 "),
            "{width}: {row}"
        );
    }
}

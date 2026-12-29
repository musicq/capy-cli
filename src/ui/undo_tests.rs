//! `/undo` and `/redo` as the user sees them

use serde_json::{Value, json};

use super::daemon_tests::{Shared, text, until};
use super::tests::*;
use super::*;
use crate::session::{How, UndoPreview};

fn says(text: &str) -> Value {
    json!({"events": [{"text": text}]})
}

/// Send a message and wait for the end of the reply
fn say(app: &mut App, message: &str) {
    send(app, message);
    finish_turn(app);
}

fn panel(app: &mut App) -> Option<String> {
    let rows = screen(app, 100, 40);
    let top = rows.iter().position(|row| row.contains(" Take back "))?;
    Some(rows[top..].join("\n"))
}

pub(super) fn take_back(app: &mut App) {
    run(app, "/undo");
    app.undo.panel.as_mut().expect("the panel").settle();
    app.typed = None;
    key(app, KeyCode::Enter);
    until(app, "the undo", |app| {
        app.undo.panel.is_none() && app.waiting.is_empty()
    });
}

fn draft(app: &App) -> String {
    app.input.draft().text
}

#[test]
fn the_message_goes_and_comes_back() {
    let (_dir, store) = temp_store();
    let model = scripted(&[says("One."), says("Two."), says("Three.")]);
    let mut app = threaded_app(model, &store, None);
    say(&mut app, "first question");
    let first = app.messages.dump();
    say(&mut app, "second question");
    let both = app.messages.dump();

    // Esc leaves everything
    send(&mut app, "/undo");
    let shown = panel(&mut app).unwrap();
    assert!(
        shown.contains("◆ \"second question\" and what came after it"),
        "{shown}"
    );
    assert!(shown.contains("No files changed"), "{shown}");
    assert!(shown.contains(" Enter take back · Esc leave "), "{shown}");
    // The Enter that sent it may come twice
    app.undo.panel.as_mut().unwrap().unsettle();
    key(&mut app, KeyCode::Enter);
    assert!(app.undo.panel.is_some());
    key(&mut app, KeyCode::Esc);
    assert_eq!(panel(&mut app), None);
    assert_eq!(app.messages.dump(), both);
    assert_eq!(draft(&app), "");

    take_back(&mut app);
    let shown = text(&mut app);
    assert!(
        shown.contains("↩ Took back \"second question\" · /redo"),
        "{shown}"
    );
    assert!(!shown.contains("Two."), "{shown}");
    assert_eq!(draft(&app), "second question");
    // Once more: the first message takes the place of the second one in the box
    take_back(&mut app);
    assert_eq!(draft(&app), "first question");
    assert!(!text(&mut app).contains("One."));
    run(&mut app, "/undo");
    assert_eq!(note_text(&app), "Nothing to take back");

    redo(&mut app);
    assert_eq!(draft(&app), "second question");
    let shown = text(&mut app);
    assert!(
        shown.contains("One.") && shown.contains("↪ Put back \"first question\""),
        "{shown}"
    );
    redo(&mut app);
    assert_eq!(draft(&app), "");
    let shown = text(&mut app);
    assert!(shown.contains("Two."));
    assert_eq!(shown.matches("↪ Put back").count(), 1, "{shown}");
    run(&mut app, "/redo");
    assert_eq!(note_text(&app), "Nothing to put back");

    // The lines are gone with the next message, and /redo is over
    take_back(&mut app);
    app.input.set_draft(Default::default());
    say(&mut app, "third question");
    let now = app.messages.dump();
    assert_eq!(now[..first.len()], first);
    assert_eq!(now.len(), first.len() + 2, "{now:#?}");
    run(&mut app, "/redo");
    assert_eq!(note_text(&app), "/redo only works until the next message");
}

/// Run a command whatever is in the box, which stays there
fn run(app: &mut App, name: &str) {
    let (command, _) = commands::parse(name).unwrap();
    if let Err(e) = commands::run(app, command, None, name.to_string()) {
        app.toast.show(ToastKind::Error, e);
    }
    until(app, "the answer", |app| app.waiting.is_empty());
}

fn redo(app: &mut App) {
    run(app, "/redo");
}

fn note_text(app: &App) -> String {
    app.toast.text().unwrap_or_default().to_string()
}

#[test]
fn text_of_the_user_in_the_box_is_never_lost() {
    let (_dir, store) = temp_store();
    let model = scripted(&[says("One."), says("Two.")]);
    let mut app = threaded_app(model, &store, None);
    say(&mut app, "first");
    say(&mut app, "second");
    typed(&mut app, "a draft");
    take_back(&mut app);
    assert_eq!(draft(&app), "second\na draft");
    // It takes back what it put there, and nothing else
    run(&mut app, "/redo");
    assert_eq!(draft(&app), "a draft");
    take_back(&mut app);
    typed(&mut app, "!");
    let changed = draft(&app);
    run(&mut app, "/redo");
    assert_eq!(draft(&app), changed);
}

#[test]
fn a_reopened_thread_looks_the_same_and_can_redo() {
    let (_dir, store) = temp_store();
    let model = scripted(&[says("One."), says("Two.")]);
    let mut app = threaded_app(model, &store, None);
    say(&mut app, "first");
    say(&mut app, "second");
    let both = app.messages.dump();
    take_back(&mut app);
    let undone = app.messages.dump();
    let (id, _) = app.thread.unwrap();
    app.leave(End::Cancelled);
    let resume = session::open(&store, id).unwrap();
    let mut app = threaded_app(model, &store, Some(resume));
    assert_eq!(app.messages.dump(), undone);
    redo(&mut app);
    assert_eq!(app.messages.dump()[..both.len()], both);
}

#[test]
fn a_second_window_follows() {
    let shared = Shared::new(&[says("One."), says("Two.")], true);
    let mut one = shared.app();
    say(&mut one, "first");
    say(&mut one, "second");
    let mut two = shared.app();
    // Both ask, and only one is answered with yes
    send(&mut two, "/undo");
    assert!(panel(&mut two).is_some());
    take_back(&mut one);
    until(&mut two, "taken back there too", |app| {
        app.receive_events();
        text(app).contains("↩ Took back \"second\"")
    });
    assert_eq!(panel(&mut two), None);
    assert_eq!(one.messages.dump(), two.messages.dump());
    // Its box is its own
    assert_eq!(draft(&two), "");
    redo(&mut two);
    until(&mut one, "put back here too", |app| {
        app.receive_events();
        text(app).contains("↪ Put back \"second\"")
    });
    assert_eq!(one.messages.dump(), two.messages.dump());
    assert_eq!(draft(&one), "");
}

#[test]
fn an_answer_to_an_old_list_shows_the_new_one() {
    let shared = Shared::new(&[says("One."), says("Two."), says("Three.")], true);
    let mut one = shared.app();
    say(&mut one, "first");
    let mut two = shared.app();
    send(&mut two, "/undo");
    let old = panel(&mut two).unwrap();
    assert!(old.contains("\"first\""), "{old}");
    // The other window goes on. This one hears of it, and its question goes
    say(&mut one, "second");
    until(&mut two, "the end of the turn", |app| {
        app.receive_events();
        text(app).contains("Two.")
    });
    assert_eq!(panel(&mut two), None);
}

#[test]
fn it_waits_for_the_reply_and_for_a_newer_process() {
    let shared = Shared::new(
        &[json!({"events": [{"text": "slow"}, {"pause_ms": 60_000}]})],
        true,
    );
    let mut app = shared.app();
    send(&mut app, "first");
    send(&mut app, "/undo");
    assert_eq!(
        note_text(&app),
        "capy is still working. Esc stops it, then /undo"
    );
    app.cancel();
    let mut old = shared.app_without(&["undo"]);
    run(&mut old, "/undo");
    assert!(note_text(&old).contains("older capy that can't undo"));
}

fn everything() -> UndoPreview {
    let ran = |ran: &str| Some(ran.to_string());
    let file = |path: &str, how: How, ran: Option<String>| {
        serde_json::from_value(json!({"path": path, "how": how, "ran": ran})).unwrap()
    };
    let mut preview: UndoPreview = serde_json::from_value(json!({
        "turn": 1, "shown": "release the parser", "token": "t", "files": [], "unchecked": true,
        "stays": [{"path": "README.md", "why": "you changed it too"}],
        "ignored": [{"path": ".env", "ran": "./setup.sh"}],
        "commands": ["git push origin main"],
        "commits": [{"id": "3f2a9c1", "title": "parser 0.4"}],
        "branch": ["main", "try-simd"],
        "unrecorded": {"count": 2, "why": "this folder is too large"},
        "tasks": [{"id": 3, "command": "npm run dev"}],
    }))
    .unwrap();
    preview.files = vec![
        file("src/parser.rs", How::Back, None),
        file("Cargo.toml", How::Back, ran("cargo add memchr")),
        file("src/simd.rs", How::Gone, None),
        file("old.rs", How::Returns, ran("./setup.sh")),
    ];
    preview
}

#[test]
fn the_panel_names_everything() {
    let mut app = App::new().unwrap();
    app.show_again(everything());
    let shown = panel(&mut app).unwrap();
    let rows: Vec<String> = shown
        .lines()
        .map(|line| line.trim_matches(['│', ' ']).to_string())
        .collect();
    assert_eq!(
        rows[1..rows.len() - 1],
        [
            "◆ \"release the parser\" and what came after it",
            "",
            "stays      README.md      you changed it too",
            "goes away  src/simd.rs    new",
            "goes back  src/parser.rs",
            "goes back  Cargo.toml     changed while `cargo add memchr` ran",
            "comes back old.rs         deleted while `./setup.sh` ran",
            "",
            "Stops task 3   npm run dev",
            "Can't be taken back: `git push origin main`",
            "1 commit stays: 3f2a9c1 \"parser 0.4\"",
            "capy switched from main to try-simd. That stays",
            ".env changed while `./setup.sh` ran. capy has no copy of it",
            "2 commands ran, and what they changed stays: this folder is too large",
            "",
            "Not checked: ignored folders, other folders, databases, the network",
        ]
    );
    assert!(
        rows.last()
            .unwrap()
            .contains(" Enter stop and take back · Esc leave ")
    );
}

/// The panel gets as many rows as it asks for, and then everything is in them
#[test]
fn nothing_is_left_out_when_there_is_room() {
    let mut app = App::new().unwrap();
    for files in [0, 1, 2, 3, 4, 13] {
        for ignored in [true, false] {
            let mut preview = everything();
            preview.stays.clear();
            preview.unrecorded = None;
            if !ignored {
                preview.ignored.clear();
            }
            preview.files = vec![preview.files[0].clone(); files];
            app.show_again(preview);
            let shown = panel(&mut app).unwrap();
            assert!(shown.contains("Stops task 3   npm run dev"), "{shown}");
            assert!(shown.contains("Not checked: "), "{shown}");
        }
    }
}

/// "Not checked" has two lines in a narrow window. It isn't cut to one to leave the other empty
#[test]
fn no_row_is_left_empty_at_the_end() {
    let mut app = App::new().unwrap();
    let mut preview = everything();
    preview.stays.clear();
    preview.unrecorded = None;
    preview.ignored.clear();
    preview.tasks.clear();
    preview.commands.clear();
    preview.commits.clear();
    preview.branch = None;
    let (mut cut, mut whole) = (0, 0);
    for files in 0..5 {
        for height in 8..30 {
            let mut preview = preview.clone();
            preview.files.truncate(files);
            app.show_again(preview);
            let rows = screen(&mut app, 52, height);
            let end = rows.iter().position(|row| row.contains("Enter take back"));
            let last = &rows[end.unwrap() - 1];
            let last = last.trim_matches(['│', ' ']);
            match last {
                "databases, the network" => whole += 1,
                _ if last.ends_with('…') => cut += 1,
                _ => assert!(!last.is_empty(), "{files} files, {height} rows: {rows:#?}"),
            }
        }
    }
    assert!(cut > 0 && whole > 0, "{cut} {whole}");
}

#[test]
fn a_long_list_scrolls_and_a_small_screen_still_has_the_answers() {
    let mut app = App::new().unwrap();
    let mut preview = everything();
    preview.stays.clear();
    preview.files = (0..26)
        .map(|n| {
            serde_json::from_value(
                json!({"path": format!("src/a/long/way/down/file-{n:02}.rs"), "how": "back"}),
            )
            .unwrap()
        })
        .collect();
    app.show_again(preview);
    let shown = panel(&mut app).unwrap();
    assert!(
        shown.contains("file-11.rs") && !shown.contains("file-12.rs"),
        "{shown}"
    );
    assert!(
        shown.contains("and 14 more") && shown.contains("PgUp PgDn scroll"),
        "{shown}"
    );
    key(&mut app, KeyCode::PageDown);
    assert!(panel(&mut app).unwrap().contains("file-23.rs"));
    key(&mut app, KeyCode::PageDown);
    let shown = panel(&mut app).unwrap();
    assert!(
        shown.contains("file-25.rs") && shown.contains("14 before these"),
        "{shown}"
    );
    key(&mut app, KeyCode::PageUp);
    key(&mut app, KeyCode::PageUp);
    assert!(panel(&mut app).unwrap().contains("file-00.rs"));

    let rows = screen(&mut app, 40, 20);
    let shown = rows.join("\n");
    assert!(
        shown.contains("Stops task 3") && shown.contains("Esc leave"),
        "{shown}"
    );
    assert!(shown.contains("file-00.rs"), "{shown}");
}

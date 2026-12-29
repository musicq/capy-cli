//! The row under a turn that changed files, as the user sees it

use serde_json::{Value, json};

use super::super::tests::*;
use super::super::undo_tests::take_back;
use super::super::*;
use super::*;
use crate::prompt::SessionPrompt;
use crate::thread::journal::Checked;

fn text(changes: &Changes, width: usize) -> String {
    let row = row(changes, width);
    assert!(wide(&row) <= width, "{width}: {row:?}");
    row.into_iter().map(|(text, _)| text).collect()
}

fn three_files(check: Option<(&str, Option<bool>)>) -> Changes {
    Changes {
        files: 3,
        added: 42,
        removed: 7,
        at_least: false,
        check: check.map(|(command, ok)| Checked {
            command: command.into(),
            ok,
            running: false,
        }),
    }
}

#[test]
fn the_row_has_one_line_at_any_width() {
    let tested = three_files(Some(("cargo test", Some(true))));
    for (width, expected) in [
        (
            100,
            "3 files changed  +42 −7 · after the last change: cargo test ✓",
        ),
        (
            61,
            "3 files changed  +42 −7 · after the last change: cargo test ✓",
        ),
        (60, "3 files changed  +42 −7 · then cargo test ✓"),
        (43, "3 files changed  +42 −7 · then cargo test ✓"),
        (42, "3 files changed  +42 −7"),
        (22, "3 files changed"),
        (10, "3 files c…"),
    ] {
        assert_eq!(text(&tested, width), expected, "{width}");
    }
    let long = three_files(Some(("cargo test --workspace --all-features", Some(false))));
    assert_eq!(
        text(&long, 50),
        "3 files changed  +42 −7 · then cargo test --wor… ✗"
    );
    let none = three_files(None);
    assert_eq!(
        text(&none, 80),
        "3 files changed  +42 −7 · after the last change: no test or build ran"
    );
    assert_eq!(
        text(&none, 60),
        "3 files changed  +42 −7 · no test or build ran"
    );
    assert_eq!(text(&none, 45), "3 files changed  +42 −7");
    for width in 0..120 {
        text(&tested, width);
        text(&long, width);
        text(&none, width);
    }
}

#[test]
fn the_row_says_what_is_known() {
    let mut changes = three_files(Some(("make", None)));
    assert!(text(&changes, 80).ends_with("make, result unknown"));
    changes.check.as_mut().unwrap().running = true;
    assert!(text(&changes, 80).ends_with("make, running"));
    let picture = Changes {
        files: 1,
        at_least: true,
        ..Changes::default()
    };
    assert_eq!(
        text(&picture, 80),
        "at least 1 file changed · after the last change: no test or build ran"
    );
}

/// An app in a project of its own, next to its store
pub fn project_app(
    model: &'static llm::Model,
    dir: &std::path::Path,
    store: &ThreadStore,
    resume: Option<session::Resume>,
) -> App {
    let root = dir.canonicalize().unwrap().join("project");
    std::fs::create_dir_all(&root).unwrap();
    App::start(Start {
        registry: &llm::REGISTRY,
        prompt: SessionPrompt::capture_in(root).unwrap(),
        skills: Some(SkillCatalog::default()),
        home: Some(dir.to_path_buf()),
        store: Some(store.clone()),
        resume,
        notes: Vec::new(),
        model: Some(model),
        manual: false,
    })
    .unwrap()
}

pub fn calls(name: &str, arguments: Value) -> Value {
    json!({"events": [{"tool_call": {"id": name, "name": name, "arguments": arguments}}]})
}

#[test]
fn the_row_stands_under_the_reply_and_goes_with_its_turn() {
    let (dir, store) = temp_store();
    let file = dir.path().join("project/a.rs");
    let model = scripted(&[
        calls("write_file", json!({"path": file, "content": "one\ntwo\n"})),
        calls("bash", json!({"command": "make --version > /dev/null; ls"})),
        json!({"events": [{"text": "It is written."}]}),
        json!({"events": [{"text": "Nothing to do."}]}),
    ]);
    let mut app = project_app(model, dir.path(), &store, None);
    send(&mut app, "write it");
    finish_turn(&mut app);
    let shown = screen(&mut app, 100, 30);
    let at = |what: &str| shown.iter().position(|row| row.contains(what)).unwrap();
    let row = "1 file changed  +2 −0 · after the last change: no test or build ran";
    assert_eq!(at(row), at("It is written.") + 2, "{shown:?}");
    let narrow = "1 file changed  +2 −0 · no test or build ran";
    assert_eq!(rows(&mut app, 60), [narrow]);
    // A turn that changed nothing has none
    send(&mut app, "more");
    finish_turn(&mut app);
    assert_eq!(rows(&mut app, 100), [row]);
    take_back(&mut app);
    assert_eq!(rows(&mut app, 100), [row]);
    let live = app.messages.dump();
    let (id, _) = app.thread.unwrap();
    app.leave(End::Cancelled);
    let resume = session::open(&store, id).unwrap();
    let mut app = project_app(model, dir.path(), &store, Some(resume));
    assert_eq!(rows(&mut app, 100), [row]);
    assert_eq!(app.messages.dump()[..3], live[..3]);
    take_back(&mut app);
    assert_eq!(rows(&mut app, 100), [""; 0]);
}

fn rows(app: &mut App, width: u16) -> Vec<String> {
    let rows = screen(app, width, 30).into_iter();
    let rows = rows.filter(|row| row.contains("changed  +"));
    rows.map(|row| row.trim().to_string()).collect()
}

//! The row under a turn that changed files, as the user sees it

use serde_json::{Value, json};

use super::super::daemon_tests::Shared;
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
            changed_files: false,
        }),
    }
}

#[test]
fn the_row_has_one_line_at_any_width() {
    let tested = three_files(Some(("cargo test", Some(true))));
    for (width, expected) in [
        (
            69,
            "3 files changed  +42 −7 · after the last change: cargo test ✓ · /diff",
        ),
        (
            68,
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
        "3 files changed  +42 −7 · after the last change: no test or build ran · /diff"
    );
    assert_eq!(
        text(&none, 60),
        "3 files changed  +42 −7 · no test or build ran"
    );
    assert_eq!(text(&none, 45), "3 files changed  +42 −7");
    for width in 1..120 {
        text(&tested, width);
        text(&long, width);
        text(&none, width);
    }
}

#[test]
fn the_row_says_what_is_known() {
    let mut changes = three_files(Some(("make", None)));
    assert!(text(&changes, 80).ends_with("make, result unknown · /diff"));
    changes.check.as_mut().unwrap().running = true;
    assert!(text(&changes, 80).ends_with("make, running · /diff"));
    let check = changes.check.as_mut().unwrap();
    (check.running, check.changed_files) = (false, true);
    // It adds something only to an answer
    assert!(text(&changes, 120).ends_with("make, result unknown · /diff"));
    changes.check.as_mut().unwrap().ok = Some(true);
    let whole =
        "3 files changed  +42 −7 · after the last change: make ✓, and changed files itself · /diff";
    assert_eq!(text(&changes, 89), whole);
    assert_eq!(format!("{} · /diff", changes.line()), whole);
    // It goes first
    let shorter = "3 files changed  +42 −7 · after the last change: make ✓ · /diff";
    assert_eq!(text(&changes, 88), shorter);
    let picture = Changes {
        files: 1,
        at_least: true,
        ..Changes::default()
    };
    assert_eq!(
        text(&picture, 80),
        "at least 1 file changed · after the last change: no test or build ran · /diff"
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
    let row = "1 file changed  +2 −0 · after the last change: no test or build ran · /diff";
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

/// The page, without its frame
fn page(app: &mut App, width: u16) -> Vec<String> {
    let rows = screen(app, width, 40).into_iter();
    let rows = rows.skip_while(|row| !row.contains("Command Palette › Changes"));
    let rows = rows.skip(1).take_while(|row| !row.contains('╰'));
    let inside = |row: String| row.split('│').nth(1).map(|row| row.trim_end().to_string());
    let mut rows: Vec<String> = rows.filter_map(inside).collect();
    // An empty line, and what the keys do
    rows.truncate(rows.len().saturating_sub(2));
    rows
}

#[test]
fn the_page_shows_each_file_with_its_lines() {
    let (dir, store) = temp_store();
    let root = dir.path().join("project");
    std::fs::create_dir_all(root.join("src")).unwrap();
    let old: String = (1..=30).map(|n| format!("line {n}\n")).collect();
    std::fs::write(root.join("src/a.rs"), &old).unwrap();
    std::fs::write(root.join("old.txt"), "one\ntwo").unwrap();
    let new = old
        .replace("line 4\n", "\tline four\n")
        .replace("line 20\n", "");
    let command = "rm old.txt; printf '\\0' > picture; sleep 0; make 2>/dev/null; true";
    let model = scripted(&[
        json!({"events": [{"text": "Hello."}]}),
        calls(
            "write_file",
            json!({"path": root.join("src/a.rs"), "content": new}),
        ),
        calls("bash", json!({"command": command})),
        json!({"events": [{"text": "Done."}]}),
    ]);
    let mut app = project_app(model, dir.path(), &store, None);
    send(&mut app, "/diff");
    let nothing = Some("Nothing changed in this thread yet");
    assert_eq!(app.toast.text(), nothing);
    app.toast = Toast::default();
    send(&mut app, "hello");
    finish_turn(&mut app);
    send(&mut app, "make it faster");
    finish_turn(&mut app);
    send(&mut app, "/diff");
    let expected = [
        "  Since before \"make it faster\" · as the files are now",
        "",
        "  old.txt  deleted  −2",
        "    1 - one",
        "    2 - two",
        "      \\ No newline at end of file",
        "",
        "  picture  new · not text",
        "",
        "  src/a.rs  +1 −2",
        "    1   line 1",
        "    2   line 2",
        "    3   line 3",
    ];
    let shown = page(&mut app, 100);
    assert_eq!(shown[..13], expected[..13]);
    assert_eq!(shown[13], "    4 - line 4");
    assert_eq!(shown[14], "    4 +   line four");
    let gap = shown.iter().position(|row| row == "    ⋯").unwrap();
    assert_eq!(
        shown[gap + 1..gap + 5],
        [
            "   17   line 17",
            "   18   line 18",
            "   19   line 19",
            "   20 - line 20",
        ]
    );
    assert_eq!(shown[gap + 5], "   20   line 21");
    key(&mut app, KeyCode::Esc);
    assert!(app.page.is_none());
    // As they are now
    std::fs::write(root.join("src/a.rs"), &old).unwrap();
    std::fs::write(root.join("old.txt"), "one\ntwo").unwrap();
    std::fs::remove_file(root.join("picture")).unwrap();
    send(&mut app, "/diff all");
    assert_eq!(
        page(&mut app, 100),
        [
            "  Since the start of this thread · as the files are now",
            "",
            "  Everything is again as it was",
        ]
    );
}

#[test]
fn a_click_on_the_row_opens_the_page() {
    let (dir, store) = temp_store();
    let file = dir.path().join("project/a");
    let model = scripted(&[
        calls("write_file", json!({"path": file, "content": "one\n"})),
        json!({"events": [{"text": "Done."}]}),
    ]);
    let mut app = project_app(model, dir.path(), &store, None);
    send(&mut app, "go");
    finish_turn(&mut app);
    let rows = screen(&mut app, 100, 40);
    let row = rows.iter().position(|row| row.contains("/diff")).unwrap();
    click(&mut app, 10, row as u16);
    assert_eq!(page(&mut app, 100)[2..], ["  a  new  +1", "    1 + one"]);
}

#[test]
fn an_older_process_cant_show_it() {
    let shared = Shared::new(&[], true);
    let mut app = shared.app_without(&["diff"]);
    send(&mut app, "/diff");
    assert_eq!(app.toast.text(), Some(OLD_CANT_DIFF));
    assert!(app.page.is_none());
}

#[test]
fn the_page_says_what_isnt_in_it() {
    let file = |path, note| json!({"path": path, "how": "changed", "note": note});
    let diff = json!({
        "files": [file("a", "not text"), file("b", "too large to compare")],
        "more": 12,
        "unrecorded": {"count": 1, "why": "git is too slow"},
    });
    let diff: Diff = serde_json::from_value(diff).unwrap();
    let model = scripted(&[]);
    let (_dir, store) = temp_store();
    let mut app = threaded_app(model, &store, None);
    app.open_page(Page::Text(TextPage::diff(Box::new(diff))));
    assert_eq!(
        page(&mut app, 60)[2..],
        [
            "",
            "  a · not text",
            "  b · too large to compare",
            "",
            "  And 12 more files",
            "",
            "  Not in here is what 1 command changed: git is",
            "  too slow",
        ]
    );
}

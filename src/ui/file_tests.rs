//! `@` in the input box of a whole App, on a folder of the test's own

use super::tests::{key, pump, screen, start_turn, typed};
use super::*;
use crate::agent::AgentEvent;

/// An App whose project has these files
fn app(files: &[&str]) -> (App, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    for file in files {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "").unwrap();
    }
    let prompt = SessionPrompt::capture_in(dir.path().to_path_buf()).unwrap();
    let skills = SkillCatalog::default();
    let app =
        App::with_registry_and_skills(&llm::REGISTRY, prompt, Some(dir.path()), skills).unwrap();
    (app, dir)
}

/// Type this, and wait until all files were found
fn ask(app: &mut App, text: &str) {
    typed(app, text);
    let since = Instant::now();
    while app.file_popup.is_looking() {
        app.file_popup.receive();
        assert!(since.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn shows_list(app: &mut App) -> bool {
    screen(app, 80, 24).join("\n").contains("─ Files ─")
}

fn draft(app: &App) -> String {
    app.input.draft().text
}

#[test]
fn an_at_lists_the_files_and_enter_puts_the_path_in() {
    let (mut app, _dir) = app(&["src/ui.rs", "src/my file.rs", "README.md"]);
    typed(&mut app, "look at @");
    let text = screen(&mut app, 80, 24).join("\n");
    assert!(text.contains("─ Files ─"), "{text}");
    ask(&mut app, "ui");
    let rows = screen(&mut app, 80, 24);
    // The message stays on screen below the list
    assert!(
        rows.iter().any(|row| row.contains("│ look at @ui")),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains("│  src/ui.rs ")),
        "{rows:#?}"
    );
    key(&mut app, KeyCode::Enter);
    assert_eq!(draft(&app), "look at @src/ui.rs ");
    assert!(!shows_list(&mut app));
    typed(&mut app, "and @my");
    key(&mut app, KeyCode::Tab);
    assert_eq!(draft(&app), "look at @src/ui.rs and @\"src/my file.rs\" ");
    assert!(app.client.history().is_empty() && app.running.is_none());
}

#[test]
fn it_stays_away_where_nobody_asks_for_a_file() {
    let (mut app, _dir) = app(&["src/ui.rs"]);
    ask(&mut app, "kui@src");
    assert!(!shows_list(&mut app));
    app.input = InputBox::default();
    // The command list's filter
    ask(&mut app, "/@src");
    assert!(!shows_list(&mut app));
    app.input = InputBox::default();
    app.on_paste("see @src".into());
    assert!(!shows_list(&mut app));
    app.input = InputBox::default();
    // Esc: from now on it is only text, and Esc isn't for anything else
    ask(&mut app, "@s");
    assert!(shows_list(&mut app));
    key(&mut app, KeyCode::Esc);
    ask(&mut app, "rc");
    assert!(!shows_list(&mut app));
    assert_eq!(draft(&app), "@src");
    // Nothing matches: Enter sends
    app.input = InputBox::default();
    ask(&mut app, "@nobody");
    assert!(!shows_list(&mut app));
    key(&mut app, KeyCode::Enter);
    assert_eq!(app.inputs.entries().last().unwrap(), "@nobody");
}

#[test]
fn a_chosen_picture_is_attached() {
    let (mut app, dir) = app(&["broken.png"]);
    image::RgbImage::new(3, 2)
        .save(dir.path().join("shot.png"))
        .unwrap();
    ask(&mut app, "this: @shot");
    key(&mut app, KeyCode::Enter);
    assert_eq!(draft(&app), "this: [image 1]");
    assert_eq!(app.toast.text(), Some("Added image 1 (3×2)"));
    // One that can't be read is a file like others, and the user hears why
    ask(&mut app, " @broken");
    key(&mut app, KeyCode::Enter);
    assert_eq!(draft(&app), "this: [image 1] @broken.png ");
    assert!(
        app.toast
            .text()
            .unwrap()
            .starts_with("this is not an image")
    );
}

#[test]
fn a_question_hides_the_list_and_the_mouse_can_choose() {
    let (mut app, _dir) = app(&["a.rs", "b.rs"]);
    ask(&mut app, "@");
    app.quitting = Some(Picker::quit("Quit?".into(), "Stop".into()));
    assert!(!shows_list(&mut app));
    app.quitting = None;
    let rows = screen(&mut app, 80, 24);
    let row = rows
        .iter()
        .position(|row| row.contains("│  b.rs "))
        .unwrap();
    for kind in [
        MouseEventKind::Moved,
        MouseEventKind::Down(ratatui::crossterm::event::MouseButton::Left),
        MouseEventKind::Up(ratatui::crossterm::event::MouseButton::Left),
    ] {
        let event = MouseEvent {
            kind,
            column: 10,
            row: row as u16,
            modifiers: KeyModifiers::NONE,
        };
        app.on_mouse(event).unwrap();
    }
    assert_eq!(draft(&app), "@b.rs ");
}

#[test]
fn what_capy_read_last_comes_first() {
    let (mut app, _dir) = app(&["a.rs", "src/deep/last.rs"]);
    let tx = start_turn(&mut app);
    tx.send(AgentEvent::Reply(llm::AssistantMessage {
        content: vec![llm::AssistantContent::ToolCall(llm::ToolCall {
            id: "1".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path": "src/deep/last.rs"}),
        })],
        stop: llm::StopReason::ToolUse,
    }))
    .unwrap();
    pump(&mut app);
    ask(&mut app, "@");
    screen(&mut app, 80, 24);
    assert_eq!(app.file_popup.paths(), ["src/deep/last.rs", "a.rs", "src/"]);
}

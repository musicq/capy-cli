//! `!` in a whole App, with real commands

use serde_json::json;

use super::super::daemon_tests::{Shared, until};
use super::super::tests::*;
use super::super::*;
use super::*;
use crate::llm::{Message, UserContent};

fn says(text: &str) -> serde_json::Value {
    json!({"events": [{"text": text}]})
}

/// Until the command that runs is over
fn finish(app: &mut App) {
    let since = Instant::now();
    while app.own_command.is_some() {
        assert!(since.elapsed() < Duration::from_secs(20), "it goes on");
        std::thread::sleep(Duration::from_millis(2));
        app.update_command();
    }
    app.receive_events();
}

fn run_line(app: &mut App, line: &str) {
    typed(app, line);
    key(app, KeyCode::Enter);
}

fn shown(app: &mut App) -> String {
    screen(app, 100, 40).join("\n")
}

fn first_message(app: &App) -> String {
    match &app.client.history()[0] {
        Message::User(content) => match &content[0] {
            UserContent::Text(text) => text.clone(),
            other => panic!("{other:?}"),
        },
        other => panic!("{other:?}"),
    }
}

#[test]
fn the_output_is_on_the_screen_and_the_model_hears_of_it_next() {
    let (_dir, store) = temp_store();
    let model = scripted(&[says("I see."), says("Yes.")]);
    let mut app = threaded_app(model, &store, None);
    run_line(&mut app, "!echo one; echo two; exit 3");
    assert!(app.input.is_empty() && !app.input.is_shell());
    finish(&mut app);
    let text = shown(&mut app);
    assert!(
        text.contains("▾ ! echo one; echo two; exit 3  · ✗ exit code 3 · 2 lines"),
        "{text}"
    );
    assert!(text.contains("└ one") && text.contains("  two"), "{text}");
    // No request was made
    assert!(app.client.history().is_empty() && app.running.is_none());
    run_line(&mut app, "!true");
    finish(&mut app);
    assert!(shown(&mut app).contains("◆ ! true  · no output"));

    send(&mut app, "what is wrong?");
    finish_turn(&mut app);
    let told = first_message(&app);
    assert!(told.contains(
        "$ echo one; echo two; exit 3\nIt ended with exit code 3. Its output:\none\ntwo\n\n$ true"
    ));
    // What tells the model isn't on the screen: the rows are
    assert!(!shown(&mut app).contains("from capy"));

    // Up brings it back as a command
    key(&mut app, KeyCode::Up);
    assert!(app.input.is_shell());
    assert_eq!(app.input.draft().text, "true");

    // The thread looks the same when it is opened again
    let live = app.messages.dump();
    let (id, _) = app.thread.unwrap();
    app.client.close_blocking();
    drop(app);
    let resume = session::open(&store, id).unwrap();
    let mut app = threaded_app(model, &store, Some(resume));
    app.receive_events();
    assert_eq!(app.messages.dump(), live);
}

#[test]
fn esc_or_ctrl_c_stops_it_and_a_message_waits_for_it() {
    let mut app = App::new().unwrap();
    let sleep = crate::shell::tests::long_sleep();
    for stop in [KeyCode::Esc, KeyCode::Char('c')] {
        run_line(&mut app, &format!("!echo begin; {sleep}"));
        let since = Instant::now();
        while !shown(&mut app).contains("└ begin") {
            assert!(since.elapsed() < Duration::from_secs(20));
            app.update_command();
        }
        assert!(shown(&mut app).contains("✻ running 0s · esc to cancel"));
        // Nothing queues
        for (line, why) in [("hello", WAIT_FOR_COMMAND), ("!ls", WAIT_FOR_COMMAND)] {
            run_line(&mut app, line);
            assert_eq!(app.toast.text(), Some(why));
            assert_eq!(app.input.draft().text, line.trim_start_matches('!'));
            app.input.clear();
        }
        let modifiers = match stop {
            KeyCode::Esc => KeyModifiers::NONE,
            _ => KeyModifiers::CONTROL,
        };
        app.on_key(KeyEvent::new(stop, modifiers));
        assert!(!app.exit);
        finish(&mut app);
        assert!(shown(&mut app).contains("✗ stopped by the user · 1 line"));
        assert!(!crate::shell::tests::is_asleep(&sleep));
    }
}

#[test]
fn during_a_reply_the_line_stays_and_esc_is_for_the_reply() {
    let mut app = App::new().unwrap();
    let _tx = start_turn(&mut app);
    run_line(&mut app, "!ls");
    assert_eq!(app.toast.text(), Some(WAIT_FOR_REPLY));
    assert!(app.own_command.is_none() && app.input.is_shell());
    key(&mut app, KeyCode::Esc);
    app.receive_events();
    assert!(app.running.is_none() && app.input.is_shell());
    // And now for the line
    key(&mut app, KeyCode::Esc);
    assert!(!app.input.is_shell());
    assert_eq!(app.input.draft().text, "ls");
}

#[test]
fn an_older_process_cannot_take_it() {
    let shared = Shared::new(&[], true);
    let mut app = shared.app_without(&["command"]);
    run_line(&mut app, "!touch never");
    assert_eq!(app.toast.text(), Some(OLD_CANT_RUN));
    assert!(app.own_command.is_none());
    assert_eq!(app.input.shell_line().as_deref(), Some("touch never"));
}

#[test]
fn a_second_window_shows_it_and_undo_leaves_it() {
    let shared = Shared::new(&[says("One."), says("Two.")], true);
    let (mut a, mut b) = (shared.app(), shared.app());
    send(&mut a, "first");
    finish_turn(&mut a);
    run_line(&mut a, "!echo mine");
    finish(&mut a);
    until(&mut b, "the command", |app| shown(app).contains("└ mine"));
    super::super::undo_tests::take_back(&mut a);
    for app in [&mut a, &mut b] {
        until(app, "the undo", |app| shown(app).contains("↩ Took back"));
        let text = shown(app);
        assert!(text.contains("└ mine") && !text.contains("One."), "{text}");
    }
    a.input.clear();
    send(&mut a, "/redo");
    until(&mut a, "the redo", |app| shown(app).contains("One."));
    assert_eq!(shown(&mut a).matches("└ mine").count(), 1);
}

#[test]
fn a_program_that_wants_the_terminal_or_leaves_says_so() {
    let command = |ended: Option<&str>, exit_code| UserCommand {
        output: "a\nb\n".into(),
        ended: ended.map(String::from),
        exit_code,
        ..UserCommand::default()
    };
    assert_eq!(state(&command(None, Some(0))), "2 lines");
    assert_eq!(
        state(&command(Some("was ended by a signal"), None)),
        "✗ ended by a signal · 2 lines"
    );
    assert_eq!(title("for f in *\ndo"), "! for f in * …");
}

#[test]
fn quitting_stops_it_and_keeps_what_it_printed() {
    let (_dir, store) = temp_store();
    let model = scripted(&[says("One.")]);
    let mut app = threaded_app(model, &store, None);
    let sleep = crate::shell::tests::long_sleep();
    run_line(&mut app, &format!("!echo begin; {sleep}"));
    let since = Instant::now();
    while !shown(&mut app).contains("└ begin") {
        assert!(since.elapsed() < Duration::from_secs(20));
        app.update_command();
    }
    let id = app.client.snapshot_now().thread_id;
    assert_eq!(id, None);
    app.leave(End::Cancelled);
    assert!(!crate::shell::tests::is_asleep(&sleep));
    let id = store.list().unwrap()[0].meta.id;
    let journal = std::fs::read_to_string(store.home().journal_file(id)).unwrap();
    assert!(journal.contains("\"output\":\"begin\\n\""), "{journal}");
    assert!(journal.contains("was stopped by the user"));
}

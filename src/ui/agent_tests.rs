//! Sub-agents as the user sees them. Each has its own lines in the script and waits for files, so nothing here depends
//! on which one is faster

use std::path::PathBuf;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::style::Modifier;
use serde_json::{Value, json};

use super::daemon_tests::{Shared, says_goodbye, text, until};
use super::tests::*;
use super::theme::TOOL_NAME;
use super::*;

const ONE: &str = "Find where approvals expire";
const TWO: &str = "Check how carts are saved";
const THREE: &str = "List the checkout tests";

struct Gates(tempfile::TempDir);

impl Gates {
    fn new() -> Self {
        Self(tempfile::tempdir().unwrap())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(name)
    }

    fn open(&self, name: &str) {
        std::fs::write(self.path(name), "").unwrap();
    }

    /// Two calls, then it writes, and waits for the file before it goes on
    fn works(&self, title: &str, gate: &str) -> [Value; 2] {
        [
            json!({"agent": title, "events": [
                {"tool_call": {"id": "g", "name": "glob", "arguments": {"pattern": "*.none"}}},
                {"tool_call": {"id": "r", "name": "read_file", "arguments": {"path": "no/such/file"}}},
                {"usage": {"input": 86000, "output": 400}}]}),
            json!({"agent": title, "events": [
                {"text": "**It is** in `a.rs:1`."}, {"wait_for_file": self.path(gate)}, {"usage": {"input": 100}}]}),
        ]
    }
}

fn start(id: &str, title: &str) -> Value {
    let arguments = json!({"title": title, "prompt": format!("Please look into it: {title}")});
    json!({"tool_call": {"id": id, "name": "agent", "arguments": arguments}})
}

fn says(text: &str) -> Value {
    json!({"events": [{"text": text}]})
}

/// One round of the TUI's loop, without the drawing
fn round(app: &mut App) {
    app.receive_events();
    app.take_held();
    app.turn.tick(&mut app.messages);
    app.update_agents();
    app.refresh_page();
}

fn sees(app: &mut App, what: &str) {
    until(app, what, |app| {
        round(app);
        text(app).contains(what)
    });
}

fn border(app: &mut App, width: u16) -> String {
    let rows = screen(app, width, 24);
    rows.into_iter().rfind(|row| row.starts_with('╭')).unwrap()
}

/// `0:03` and the like as `T`, so that a slow machine sees the same
fn timeless(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("0:") {
        let digits = rest[at + 2..].chars().take_while(char::is_ascii_digit);
        let end = at + 2 + digits.count();
        out.push_str(&rest[..at]);
        out.push_str(if end == at + 4 { "T" } else { &rest[at..end] });
        rest = &rest[end..];
    }
    out + rest
}

/// The lines of the message area that have something on them
fn lines(app: &mut App, width: u16) -> Vec<String> {
    let rows = screen(app, width, 40);
    let input = rows.iter().rposition(|row| row.starts_with('╭')).unwrap();
    rows[..input]
        .iter()
        .map(|row| timeless(row.trim()))
        .filter(|row| !row.is_empty())
        .collect()
}

fn three(gates: &Gates) -> Vec<Value> {
    let mut script = vec![
        json!({"events": [{"text": "Three things at once."}, start("a", ONE), start("b", TWO), start("c", THREE),
                          {"usage": {"input": 1000}}]}),
        says("I will answer when they have reported."),
        json!({"expect": {"last_user_contains": "It is"}, "events": [{"text": "It is the lock."}]}),
    ];
    for (title, gate) in [(ONE, "one"), (TWO, "two"), (THREE, "three")] {
        script.extend(gates.works(title, gate));
    }
    script
}

#[test]
fn a_row_goes_on_after_its_turn_and_a_window_opened_later_shows_the_same() {
    let gates = Gates::new();
    let shared = Shared::new(&three(&gates), true);
    let mut app = shared.app();
    send(&mut app, "why?");
    sees(&mut app, "I will answer when");
    finish_turn(&mut app);
    until(&mut app, "three that write", |app| {
        round(app);
        text(app).matches("86.4k tokens · writing").count() == 3
    });
    let shown = lines(&mut app, 80);
    // The turn is over, and nothing is folded
    let rows = [
        "◆ agent  Find where approvals expire",
        "T · 86.4k tokens · writing",
        "◆ agent  Check how carts are saved",
        "T · 86.4k tokens · writing",
        "◆ agent  List the checkout tests",
        "T · 86.4k tokens · writing",
        "● I will answer when they have reported.",
    ];
    assert_eq!(shown[shown.len() - rows.len()..], rows, "{shown:#?}");
    let label = border(&mut app, 80);
    // The cost includes theirs
    assert!(
        label.contains("─ 3 agents running ─ $0.2") && label.contains(" ─ scripted "),
        "{label}"
    );
    assert!(app.next_wakeup().unwrap() <= Duration::from_secs(1));
    let mut late = shared.app();
    sees(&mut late, "writing");
    assert_eq!(lines(&mut late, 80), shown);

    // One ends: its row and a line say so, and no turn starts
    gates.open("two");
    sees(&mut app, "✓ agent 2 finished · 0:");
    assert!(
        lines(&mut app, 80).contains(&"done · T · 86.5k tokens".into()),
        "{:#?}",
        lines(&mut app, 80)
    );
    assert!(app.running.is_none());
    gates.open("one");
    gates.open("three");
    sees(&mut app, "It is the lock.");
    finish_turn(&mut app);
    let shown = lines(&mut app, 80);
    let ended = |line: &&String| *line == "done · T · 86.5k tokens";
    assert_eq!(shown.iter().filter(ended).count(), 3, "{shown:#?}");
    assert!(!border(&mut app, 80).contains("agent"));
    let mut late = shared.app();
    sees(&mut late, "It is the lock.");
    assert_eq!(lines(&mut late, 80), shown);

    // The card on the border says what was theirs
    let row = border(&mut app, 80);
    let at = row.chars().position(|c| c == '$').unwrap() as u16;
    let y = screen(&mut app, 80, 24)
        .iter()
        .rposition(|row| row.starts_with('╭'))
        .unwrap();
    mouse(&mut app, MouseEventKind::Moved, at, y as u16);
    let card = screen(&mut app, 80, 24);
    let total = usize::from(row_of(&card, "│ total "));
    assert!(card[total].contains("260,500"), "{card:#?}");
    let agents = card[total + 1].split_once("│ of which agents").unwrap().1;
    let agents: Vec<&str> = agents.split_whitespace().take(2).collect();
    assert_eq!(agents, ["259,500", "$0.26"], "{card:#?}");
}

/// Open /tasks
fn tasks(app: &mut App) {
    typed(app, "/tasks");
    key(app, KeyCode::Enter);
}

#[test]
fn a_click_on_the_row_or_tasks_opens_its_page_and_s_stops_it() {
    let gates = Gates::new();
    let shared = Shared::new(&three(&gates), true);
    let mut app = shared.app();
    send(&mut app, "why?");
    sees(&mut app, "I will answer when");
    finish_turn(&mut app);
    until(&mut app, "three that write", |app| {
        round(app);
        text(app).matches("tokens · writing").count() == 3
    });

    // The row under the mouse is a link
    let rows = screen(&mut app, 80, 24);
    let at = row_of(&rows, ONE);
    mouse(&mut app, MouseEventKind::Moved, 20, at + 1);
    assert_eq!(app.pointer, Pointer::Hand);
    let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    let cell = |x| terminal.backend().buffer()[(x, at)].clone();
    let (mark, name, title) = (cell(1), cell(3), cell(10));
    assert_eq!((mark.symbol(), mark.fg), ("◆", ACCENT));
    assert_eq!((name.symbol(), name.fg), ("a", TOOL_NAME));
    assert_eq!(title.symbol(), "F");
    assert!(
        title
            .modifier
            .contains(Modifier::UNDERLINED | Modifier::BOLD)
    );
    assert!(!name.modifier.contains(Modifier::UNDERLINED));

    click(&mut app, 20, at + 1);
    let rows = modal(&mut app);
    assert!(
        rows[0].starts_with("─ Command Palette › Tasks › Agent 1 ─"),
        "{rows:#?}"
    );
    // Where it wraps depends on the length of the test model's name
    let words = |rows: &[String]| {
        let text = timeless(&rows.join(" "));
        text.split_whitespace().collect::<Vec<_>>().join(" ")
    };
    let body = words(&rows[1..]);
    assert!(body.starts_with("explore · scripted-"), "{rows:#?}");
    let about = " · running, T · 2 requests · 86.4k tokens · $0.09 Find where approvals expire Please look into it: \
                 Find where approvals expire glob *.none · no files read_file no/such/file · ✗ Error: cannot read \
                 no/such/file";
    assert!(body.contains(about), "{rows:#?}");
    let at_title = rows.iter().position(|row| row == ONE).unwrap();
    assert!(
        rows[at_title - 1].is_empty() && rows[at_title + 2].is_empty(),
        "{rows:#?}"
    );
    assert_eq!(note(&mut app), "↑↓ scroll · S stop agent · Esc close");
    key(&mut app, KeyCode::Esc);
    assert!(app.page.is_none());

    // Both kinds are in the list
    tasks(&mut app);
    let rows = modal(&mut app);
    let row = timeless(&rows[3]);
    assert!(
        row.starts_with("1  agent  Find where approvals expire ") && row.ends_with(" running T"),
        "{rows:#?}"
    );
    typed(&mut app, "carts");
    key(&mut app, KeyCode::Enter);
    assert!(modal(&mut app)[0].contains("› Agent 2 ─"));
    key(&mut app, KeyCode::Char('s'));
    until(&mut app, "its end", |app| {
        round(app);
        modal(app).concat().contains(" · stopped, 0:")
    });
    assert_eq!(note(&mut app), "↑↓ scroll · drag to copy · Esc back");
    for _ in 0..3 {
        key(&mut app, KeyCode::Esc);
    }
    sees(&mut app, "■ agent 2 was stopped · 0:");
    assert!(lines(&mut app, 80).contains(&"stopped · T · 86.4k tokens".into()));
    assert!(app.running.is_none() && app.tasks.len() == 2);
    // The report is on the page after the end too, as Markdown
    gates.open("one");
    sees(&mut app, "✓ agent 1 finished");
    let at = row_of(&screen(&mut app, 80, 24), ONE);
    click(&mut app, 20, at);
    let rows = modal(&mut app);
    let report = rows
        .iter()
        .position(|row| row == "It is in a.rs:1.")
        .unwrap();
    assert!(
        rows[report - 1].is_empty() && !rows[report - 2].is_empty(),
        "{rows:#?}"
    );
    let rows = timeless(&rows.concat());
    assert!(rows.contains(" · done, T · ") && rows.contains("It is in a.rs:1."));
}

#[test]
fn esc_stops_the_reply_and_says_who_goes_on() {
    let gates = Gates::new();
    let mut script = vec![
        json!({"events": [start("a", ONE), start("b", TWO)]}),
        json!({"events": [{"text": "Half"}, {"wait_for_file": gates.path("never")}]}),
        json!({"expect": {"last_user_contains": "go on"}, "events": [{"text": "Then both."}]}),
    ];
    script.extend(gates.works(ONE, "one"));
    script.extend(gates.works(TWO, "never"));
    let shared = Shared::new(&script, true);
    let mut app = shared.app();
    send(&mut app, "why?");
    sees(&mut app, "Half");
    key(&mut app, KeyCode::Esc);
    until(&mut app, "the end of the turn", |app| app.running.is_none());
    assert_eq!(
        app.toast.text(),
        Some("Stopped. 2 agents are still running · /tasks")
    );
    // An end starts nothing now; the next message takes it along
    gates.open("one");
    sees(&mut app, "✓ agent 1 finished");
    assert!(app.running.is_none());
    let label = border(&mut app, 80);
    assert!(label.contains("─ 1 agent running · 0:"), "{label}");
    assert_eq!(shared.app().toast.text(), None);
    send(&mut app, "go on");
    sees(&mut app, "Then both.");
    finish_turn(&mut app);
}

#[test]
fn a_fifth_is_refused_and_quitting_asks() {
    let gates = Gates::new();
    let command = format!(
        "until [ -e {} ]; do sleep 0.02; done",
        gates.path("never").display()
    );
    let bash = json!({"tool_call": {"id": "x", "name": "bash",
                                    "arguments": {"command": command, "background": true}}});
    let mut script = vec![
        json!({"events": [start("a", ONE), start("b", TWO), start("c", THREE), start("d", "Four"),
                          start("e", "Five"), bash]}),
        says("Four run."),
    ];
    for title in [ONE, TWO, THREE, "Four"] {
        script.extend(gates.works(title, "never"));
    }
    let (_dir, store) = temp_store();
    let mut app = threaded_app(scripted(&script), &store, None);
    send(&mut app, "go");
    sees(&mut app, "Four run.");
    finish_turn(&mut app);
    // Each has made its calls, which are looked for at the end
    until(&mut app, "all of them", |app| {
        round(app);
        let agents = app.tasks.iter().filter_map(|task| task.agent.as_ref());
        let writing = agents.filter(|agent| agent.doing.as_deref() == Some("writing"));
        app.tasks.len() == 5 && writing.count() == 4
    });
    // Not started: it stays a call that failed, and folds with the one after it
    assert!(text(&mut app).contains("2 tool calls · agent, bash · 1 failed"));
    let label = border(&mut app, 80);
    assert!(label.contains(" 4 agents, 1 task running "), "{label}");
    let label = border(&mut app, 36);
    assert!(label.contains(" 5 running "), "{label}");
    app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert!(!app.exit);
    assert_eq!(modal(&mut app)[3..5], ["Stay", "Stop them all and quit"]);
    assert_eq!(
        note(&mut app),
        "4 agents and 1 task are still running, and quitting stops them"
    );
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert!(app.exit);
    let id = app.thread.unwrap().0;
    assert_eq!(
        app.leave(End::Cancelled),
        Some(says_goodbye(&store, id, false))
    );
    // Opened again: they were interrupted, and what they did is still there
    let resumed = session::open(&store, id).unwrap();
    let mut again = threaded_app(scripted(&[]), &store, Some(resumed));
    sees(
        &mut again,
        "■ agent 1 was interrupted: capy stopped while it ran",
    );
    let shown = lines(&mut again, 80);
    let row = shown.iter().position(|row| row.contains(ONE)).unwrap();
    assert!(shown[row + 1].starts_with("interrupted · T"), "{shown:#?}");
    tasks(&mut again);
    typed(&mut again, "agent");
    key(&mut again, KeyCode::Enter);
    let rows = modal(&mut again).concat();
    assert!(rows.contains("› Agent 4 ─") && rows.contains(" · interrupted, "));
    assert!(rows.contains("Please look into it: Four") && rows.contains("glob  *.none"));
}

#[test]
fn quitting_while_only_an_agent_runs() {
    let gates = Gates::new();
    let mut script = vec![json!({"events": [start("a", ONE)]}), says("It looks.")];
    script.extend(gates.works(ONE, "one"));
    let one_runs = |app: &mut App| {
        send(app, "go");
        sees(app, "It looks.");
        finish_turn(app);
        assert!(app.running.is_none() && app.tasks.len() == 1);
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    };

    // In a background process it goes on: no question, and the way back to it
    let shared = Shared::new(&script, true);
    let mut app = shared.app();
    one_runs(&mut app);
    assert!(app.exit && app.quitting.is_none());
    let id = app.thread.unwrap().0;
    let goodbye = app.leave(End::Cancelled).unwrap();
    assert_eq!(goodbye, says_goodbye(shared.store(), id, true));
    let said = goodbye.text(false);
    assert!(said.contains("This thread is still running in the background.\nTo go back to it:  "));
    drop(app);
    gates.open("one");
    let mut back = shared.app();
    sees(&mut back, "✓ agent 1 finished");

    // Without one, quitting would stop it
    let gates = Gates::new();
    script.truncate(2);
    script.extend(gates.works(ONE, "never"));
    let (_dir, store) = temp_store();
    let mut app = threaded_app(scripted(&script), &store, None);
    one_runs(&mut app);
    assert!(!app.exit);
    assert_eq!(modal(&mut app)[3..5], ["Stay", "Stop the agent and quit"]);
    assert_eq!(
        note(&mut app),
        "1 agent is still running, and quitting stops it"
    );
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert!(app.exit);
    let id = app.thread.unwrap().0;
    let goodbye = app.leave(End::Cancelled).unwrap();
    assert_eq!(goodbye, says_goodbye(&store, id, false));
    assert!(!goodbye.text(false).contains("running"));
}

#[test]
fn a_narrow_screen_cuts_the_state_and_keeps_the_row_two_lines_high() {
    let mut list = MessageList::default();
    let index = list.push(Role::Tool, "agent  x".into());
    list.set_agent(index, 1, "转换 the carts");
    let state = "0:24 · 86.4k tokens · grep  expire_approval  in src";
    assert!(list.update_agent(1, "转换 the carts", state));
    assert!(!list.update_agent(1, "转换 the carts", state));
    assert!(!list.update_agent(2, "other", state));
    let draw = |list: &mut MessageList, width: u16| -> Vec<String> {
        let area = Rect::new(0, 0, width, 3);
        let mut buf = Buffer::empty(area);
        ratatui::widgets::Widget::render(list, area, &mut buf);
        let row = |y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>();
        (0..3).map(|y| row(y).trim().to_string()).collect()
    };
    assert_eq!(draw(&mut list, 30)[1], "0:24 · 86.4k tokens · gr…");
    // Every width draws, also one that has no room for anything
    for width in 1..60 {
        draw(&mut list, width);
    }
}

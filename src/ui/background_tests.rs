//! Talking to capy while it works, and background tasks, as the user sees them. The commands wait for files, so nothing
//! here depends on how fast the machine is

use std::path::PathBuf;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use serde_json::{Value, json};

use super::daemon_tests::{Shared, says_goodbye, shows, text, until, waits_for};
use super::tests::*;
use super::*;

/// Files the scripted commands wait for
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

    /// Prints `said`, then waits for the file
    fn command(&self, said: &str, name: &str) -> String {
        let gate = self.path(name);
        format!(
            "echo {said}; until [ -e {} ]; do sleep 0.02; done; echo over",
            gate.display()
        )
    }
}

fn bash(command: &str, background: bool) -> Value {
    let arguments = json!({"command": command, "background": background});
    json!({"tool_call": {"id": "c1", "name": "bash", "arguments": arguments}})
}

fn says(text: &str) -> Value {
    json!({"events": [{"text": text}]})
}

/// One round of the TUI's loop, without the drawing
fn round(app: &mut App) {
    app.receive_events();
    app.take_held();
    app.turn.tick(&mut app.messages);
    app.refresh_page();
}

fn sees(app: &mut App, what: &str) {
    until(app, what, |app| {
        round(app);
        flat(app).contains(what)
    });
}

/// The screen as one line, so that it doesn't matter where a long command wraps
fn flat(app: &mut App) -> String {
    let words = text(app);
    words.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn image() -> Attachment {
    Attachment {
        mime: "image/png",
        data: "aGk=".into(),
        width: 4,
        height: 3,
    }
}

fn draft(app: &App) -> String {
    app.input.draft().text
}

fn on_screen(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.render(frame)).unwrap();
    let buf = terminal.backend().buffer();
    (0..height)
        .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect())
        .collect()
}

#[test]
fn enter_steers_tab_queues_and_up_takes_the_last_one_back() {
    let gates = Gates::new();
    let shared = Shared::new(
        &[
            waits_for(&gates.path("go")),
            json!({"expect": {"last_user_contains": "steer me"}, "events": [{"text": "Steered."}]}),
            json!({"expect": {"last_user_contains": "first"}, "events": [{"text": "Queued."}]}),
        ],
        true,
    );
    let mut app = shared.app();
    assert!(!bottom_row(&mut app, 80).contains("Enter"));
    assert!(text(&mut app).contains("Ask anything, or type / for commands"));
    // Idle, Tab is a key for the text
    key(&mut app, KeyCode::Tab);
    assert!(app.queue.is_empty() && !draft(&app).is_empty());
    app.input.set_draft(input::Draft::default());

    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    assert!(text(&mut app).contains("Type a message while it works"));
    // Nothing typed: neither key does anything
    key(&mut app, KeyCode::Tab);
    key(&mut app, KeyCode::Enter);
    assert!(app.queue.is_empty() && draft(&app).is_empty());

    typed(&mut app, "first");
    key(&mut app, KeyCode::Tab);
    typed(&mut app, "second");
    app.attach(image());
    key(&mut app, KeyCode::Tab);
    typed(&mut app, "steer me");
    key(&mut app, KeyCode::Enter);
    assert!(draft(&app).is_empty() && app.running.is_some());
    let rows = screen(&mut app, 80, 24);
    let at = usize::from(row_of(&rows, "↑ edit last"));
    assert!(rows[at + 1].starts_with('╭'), "{rows:#?}");
    let list: Vec<&str> = rows[at - 3..=at].iter().map(|row| row.trim()).collect();
    assert_eq!(
        list,
        [
            "steer     steer me",
            "queued 1  first",
            "queued 2  second [image 4×3]",
            "↑ edit last"
        ]
    );

    // With something typed Up moves the cursor, as always
    typed(&mut app, "x");
    key(&mut app, KeyCode::Up);
    assert_eq!(app.queue.len(), 3);
    key(&mut app, KeyCode::Backspace);
    app.input.set_draft(input::Draft::default());
    key(&mut app, KeyCode::Up);
    assert_eq!(draft(&app), "second [image 1]");
    assert_eq!(app.input.draft().images.len(), 1);
    until(&mut app, "the queue without it", |app| app.queue.len() == 2);

    // The turn goes on with the steer, the queue follows. None of it is lost or doubled
    gates.open("go");
    shows(&mut app, "Queued.");
    finish_turn(&mut app);
    let text = text(&mut app);
    assert!(!text.contains("edit last") && app.queue.is_empty());
    let at = |what: &str| text.find(what).unwrap_or_else(|| panic!("{what}: {text}"));
    assert!(at("steer me") < at("Steered.") && at("Steered.") < at("first"));
    assert_eq!(text.matches("steer me").count(), 1);
    assert_eq!(draft(&app), "second [image 1]");
}

#[test]
fn up_goes_through_the_history_once_nothing_waits() {
    let gates = Gates::new();
    let shared = Shared::new(&[waits_for(&gates.path("go"))], true);
    let mut app = shared.app();
    typed(&mut app, "tell me");
    key(&mut app, KeyCode::Enter);
    shows(&mut app, "Half of it");
    key(&mut app, KeyCode::Up);
    assert_eq!(draft(&app), "tell me");
}

#[test]
fn after_esc_what_waited_is_back_above_the_draft() {
    let gates = Gates::new();
    let shared = Shared::new(&[waits_for(&gates.path("never"))], true);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    for text in ["one", "two"] {
        typed(&mut app, text);
        app.attach(image());
        key(&mut app, KeyCode::Tab);
    }
    typed(&mut app, "my draft ");
    app.attach(image());
    key(&mut app, KeyCode::Esc);
    until(&mut app, "the messages in the box", |app| {
        round(app);
        app.running.is_none() && app.queue.is_empty() && app.waiting.is_empty()
    });
    assert_eq!(
        draft(&app),
        "one [image 3]\ntwo [image 2]\nmy draft [image 1]"
    );
    assert_eq!(app.input.draft().images.len(), 3);
    assert!(text(&mut app).contains("⚠ cancelled"));
}

#[test]
fn a_failed_reply_gives_them_back_too_and_so_does_a_thread_that_is_opened_again() {
    let gates = Gates::new();
    let shared = Shared::new(
        &[json!({"events": [
            {"text": "Half"}, {"wait_for_file": gates.path("go")},
        ], "error": {"message": "overloaded"}})],
        true,
    );
    let (mut app, mut other) = (shared.app(), shared.app());
    send(&mut app, "tell me");
    shows(&mut app, "Half");
    typed(&mut app, "then this");
    key(&mut app, KeyCode::Tab);
    shows(&mut other, "queued 1  then this");
    gates.open("go");
    sees(&mut app, "request failed");
    until(&mut app, "the message in the box", |app| {
        round(app);
        draft(app) == "then this"
    });
    shows(&mut other, "request failed");
}

#[test]
fn the_palettes_own_keys_win_and_commands_are_not_queued() {
    let gates = Gates::new();
    let shared = Shared::new(&[waits_for(&gates.path("never"))], true);
    let mut app = shared.app();
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    // Tab runs the row, it doesn't queue "/ta"
    typed(&mut app, "/ta");
    key(&mut app, KeyCode::Tab);
    assert_eq!(page(&mut app).as_deref(), Some("Tasks"));
    assert!(app.queue.is_empty());
    assert!(
        modal(&mut app)
            .iter()
            .any(|row| row == "nothing has run in the background in this thread yet")
    );
    // Esc goes back to the list, then closes it, and only then stops the reply
    key(&mut app, KeyCode::Esc);
    assert!(app.page.is_none() && app.running.is_some());
    key(&mut app, KeyCode::Esc);
    assert!(app.running.is_some());
    // One with arguments is for capy too, whichever key
    app.input.set_draft(input::Draft::default());
    typed(&mut app, "/model some/thing");
    key(&mut app, KeyCode::Tab);
    assert_eq!(app.toast.text(), Some(REPLY_RUNNING));
    assert_eq!(draft(&app), "/model some/thing");
    assert!(app.queue.is_empty());
    key(&mut app, KeyCode::Esc);
    until(&mut app, "the end", |app| app.running.is_none());
}

#[test]
fn with_an_older_process_a_message_still_has_to_wait() {
    let gates = Gates::new();
    let shared = Shared::new(&[waits_for(&gates.path("go"))], true);
    let mut app = shared.app_without(&["waiting", "tasks"]);
    send(&mut app, "tell me");
    shows(&mut app, "Half of it");
    typed(&mut app, "more");
    for code in [KeyCode::Enter, KeyCode::Tab] {
        key(&mut app, code);
        assert_eq!(app.toast.text(), Some(OLD_PROCESS));
        assert_eq!(draft(&app), "more");
    }
    // `capy -c "more"`
    app.input.set_draft(input::Draft::default());
    app.type_and_send("more");
    assert_eq!(app.toast.text(), Some(OLD_PROCESS));
    assert_eq!(draft(&app), "more");
    app.input.set_draft(input::Draft::default());
    typed(&mut app, "/tasks");
    key(&mut app, KeyCode::Enter);
    assert!(app.page.is_none());
    assert!(failure(&mut app).contains("an older capy without background tasks"));
    gates.open("go");
    finish_turn(&mut app);
}

#[test]
fn a_steer_moves_the_command_and_its_end_is_a_line_not_a_message() {
    let gates = Gates::new();
    let command = gates.command("converting", "done");
    let shared = Shared::new(
        &[
            json!({"events": [{"text": "On it."}, bash(&command, false), {"usage": {"input": 93000, "output": 500}}]}),
            json!({"expect": {"last_user_contains": "how big"}, "events": [{"text": "About 40 MB."}]}),
            json!({"expect": {"last_user_contains": "Background task 1 finished"}, "events": [{"text": "It is done."}]}),
        ],
        true,
    );
    let mut app = shared.app();
    send(&mut app, "convert it");
    // The command shows for how long it has run, also to a window that is opened now
    sees(&mut app, "· 0:01");
    sees(&mut shared.app(), "· 0:0");
    typed(&mut app, "how big");
    key(&mut app, KeyCode::Enter);
    sees(&mut app, "moved to background · task 1");
    sees(&mut app, "About 40 MB.");
    finish_turn(&mut app);

    let top = |app: &mut App, width| {
        let rows = on_screen(app, width, 24);
        rows.into_iter().rfind(|row| row.starts_with('╭')).unwrap()
    };
    let border = top(&mut app, 80);
    assert!(
        border.contains("─ 1 task running · 0:0") && border.contains(" ─ $0.09 ─ scripted "),
        "{border}"
    );
    let label = app.next_wakeup().unwrap();
    assert!(label <= Duration::from_secs(1));
    // Less room: a shorter label beside the cost, then the task alone, then nothing. The model's name is as long
    // as the test's number, so the widths count from it
    let name = super::model_label::short_name(&app.model.id)
        .chars()
        .count() as u16;
    // Corners 4, model name 2 + 1, cost 7 + 1
    let room = |tasks: u16| 4 + name + 3 + 8 + tasks;
    let border = top(&mut app, room(16));
    assert!(border.contains("─ 1 task running ─ $0.09 ─"), "{border}");
    let border = top(&mut app, room(8));
    assert!(border.contains("─ 1 task ─ $0.09 ─"), "{border}");
    let narrow = top(&mut app, room(2));
    assert!(
        narrow.contains(" 1 task ") && !narrow.contains('$'),
        "{narrow}"
    );
    for width in 1..24 {
        for height in 1..14 {
            on_screen(&mut app, width, height);
        }
    }

    gates.open("done");
    sees(&mut app, "It is done.");
    finish_turn(&mut app);
    let after = text(&mut app);
    assert!(after.contains("  ✓ task 1 finished · 0:0"), "{after}");
    assert!(after.contains(" · exit 0"));
    // What the model was told isn't shown as if the user had said it
    assert!(!after.contains("Background task 1"), "{after}");
    assert!(!after.contains("task running") && app.tasks.is_empty());

    // Opened again it looks the same
    let id = app.thread.unwrap().0;
    drop(app);
    let mut again = shared.app();
    assert_eq!(again.thread.unwrap().0, id);
    let lines = |text: &str| -> Vec<String> {
        let rows = text.lines().filter(|row| !row.starts_with(['╭', '╰']));
        rows.map(str::to_string).collect()
    };
    assert_eq!(lines(&text(&mut again)), lines(&after));
}

#[test]
fn the_tasks_page_lists_filters_shows_output_and_stops() {
    let gates = Gates::new();
    let long = gates.command("$(printf '\\033[32mStream\\033[0m')", "never");
    let fails = format!("{}; exit 3", gates.command("转换完成", "fail"));
    let shared = Shared::new(
        &[
            json!({"events": [bash(&long, true)]}),
            json!({"events": [{"tool_call": {"id": "c2", "name": "bash",
                "arguments": {"command": fails, "background": true}}}]}),
            says("Both started."),
            says("One failed."),
        ],
        true,
    );
    let mut app = shared.app();
    send(&mut app, "go");
    sees(&mut app, "Both started.");
    gates.open("fail");
    sees(&mut app, "✗ task 2 failed · 0:0");
    sees(&mut app, "One failed.");
    finish_turn(&mut app);
    typed(&mut app, "/tasks");
    key(&mut app, KeyCode::Enter);
    let rows = modal(&mut app);
    assert!(
        rows[0].starts_with("─ Command Palette › Tasks ─"),
        "{rows:#?}"
    );
    assert!(rows[3].starts_with("1  echo $(printf") && rows[3].contains("running 0:0"));
    assert!(
        rows[4].starts_with("2  echo 转 换 完 成 ; until") && rows[4].contains("failed 0:0"),
        "{rows:#?}"
    );
    assert_eq!(note(&mut app), "↑↓ choose · Enter open · Esc back");
    // By command, state or number. The page goes on asking, and keeps the filter
    typed(&mut app, "FAIL");
    assert!(modal(&mut app)[3].starts_with("2  echo"));
    app.refresh_soon();
    let asked = app.refreshed;
    until(&mut app, "newer rows", |app| {
        round(app);
        app.refreshed != asked && app.waiting.is_empty()
    });
    assert!(modal(&mut app)[3].starts_with("2  echo") && modal(&mut app)[4].is_empty());
    for _ in 0..4 {
        key(&mut app, KeyCode::Backspace);
    }
    typed(&mut app, "running");
    key(&mut app, KeyCode::Enter);
    let rows = modal(&mut app);
    assert!(
        rows[0].starts_with("─ Command Palette › Tasks › Task 1 ─"),
        "{rows:#?}"
    );
    assert!(rows[1].starts_with("Command   echo $(printf"), "{rows:#?}");
    let whole = rows.join("\n");
    assert!(whole.contains("State     running, 0:0"), "{whole}");
    assert!(whole.contains("Log file  kept in the thread's folder"));
    // Without the colour codes
    assert!(whole.contains("\nStream\n"), "{whole}");
    assert_eq!(
        note(&mut app),
        "↑↓ scroll · drag to copy · S stop task · Esc back"
    );
    // It is only stopped here, and says so while it is open
    key(&mut app, KeyCode::Char('s'));
    until(&mut app, "the end of the task", |app| {
        round(app);
        modal(app).join("\n").contains("State     stopped, 0:0")
    });
    assert_eq!(note(&mut app), "↑↓ scroll · drag to copy · Esc back");
    key(&mut app, KeyCode::Char('s'));
    // Back to the list, with the filter as it was
    key(&mut app, KeyCode::Esc);
    until(&mut app, "the list as it is now", |app| {
        round(app);
        modal(app)
            .get(3)
            .is_some_and(|row| row == "no matching task")
    });
    assert_eq!(modal(&mut app)[1], "> running");
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Esc);
    assert!(app.page.is_none());
    // Stopping it is no reason for a reply
    assert!(text(&mut app).contains("■ task 1 was stopped · 0:0"));
    assert!(app.running.is_none() && app.tasks.is_empty());
}

#[test]
fn the_output_page_grows_and_keeps_its_place() {
    let info = |state| TaskInfo {
        id: 1,
        command: "seq".into(),
        call_id: "c".into(),
        state,
        exit_code: None,
        stopped_by: None,
        started_ms: crate::thread::now_ms(),
        elapsed_ms: None,
        tail: String::new(),
        agent: None,
    };
    let page = |lines: std::ops::Range<usize>, note: &str| {
        let lines: Vec<String> = lines.map(|i| format!("line {i}")).collect();
        let output = format!("{note}{}", lines.join("\n"));
        tasks::TaskText::new(&info(TaskState::Running), output, false, false)
    };
    let mut app = App::new().unwrap();
    app.open_page(Page::Text(TextPage::task(1, page(0..3, ""))));
    let body = |app: &mut App| modal(app)[1..].join("\n");
    assert!(body(&mut app).contains("line 2") && !body(&mut app).contains("Log file"));
    let update = |app: &mut App, text| {
        let Some(Page::Text(page)) = app.shown_page() else {
            panic!("no page");
        };
        page.update_task(1, text);
    };
    // It fitted: the top stays
    update(&mut app, page(0..50, ""));
    assert!(modal(&mut app)[1].starts_with("Command   seq"));
    key(&mut app, KeyCode::Down);
    let top = modal(&mut app)[1].clone();
    assert!(top.starts_with("State"), "{top}");
    update(&mut app, page(0..60, ""));
    assert!(modal(&mut app)[1].starts_with("State"));
    // At the end it follows
    for _ in 0..20 {
        key(&mut app, KeyCode::PageDown);
        modal(&mut app);
    }
    assert!(body(&mut app).contains("line 59"));
    update(&mut app, page(0..70, ""));
    assert!(body(&mut app).contains("line 69"));
    // In the middle of an output whose beginning is cut, what is being read stays
    key(&mut app, KeyCode::PageUp);
    let before = body(&mut app);
    update(&mut app, page(40..90, "... (400 characters cut)\n"));
    let after = body(&mut app);
    assert_eq!(before.lines().next(), after.lines().next());
}

#[test]
fn quitting_asks_only_when_it_would_stop_a_task() {
    let gates = Gates::new();
    let script = [
        json!({"events": [bash(&gates.command("a", "never"), true)]}),
        says("Started."),
    ];
    let ctrl_c = |app: &mut App| {
        app.on_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
    };
    // The background process keeps it running
    let shared = Shared::new(&script, true);
    let mut app = shared.app();
    send(&mut app, "go");
    sees(&mut app, "Started.");
    finish_turn(&mut app);
    until(&mut app, "the task", |app| app.tasks.len() == 1);
    ctrl_c(&mut app);
    assert!(app.exit && app.quitting.is_none());
    let id = app.thread.unwrap().0;
    assert_eq!(
        app.leave(End::Cancelled),
        Some(says_goodbye(shared.store(), id, true))
    );

    // In a thread that isn't on disk nobody could come back to it
    let unsaved = Shared::new(&script, false);
    let mut app = unsaved.app();
    send(&mut app, "go");
    sees(&mut app, "Started.");
    finish_turn(&mut app);
    until(&mut app, "the task", |app| app.tasks.len() == 1);
    ctrl_c(&mut app);
    assert!(!app.exit);

    // Without a background process it would stop
    let (_dir, store) = temp_store();
    let mut app = threaded_app(scripted(&script), &store, None);
    send(&mut app, "go");
    sees(&mut app, "Started.");
    finish_turn(&mut app);
    until(&mut app, "the task", |app| app.tasks.len() == 1);
    ctrl_c(&mut app);
    assert!(!app.exit);
    let rows = modal(&mut app);
    assert!(
        rows[0].starts_with("─ Command Palette › Quit ─"),
        "{rows:#?}"
    );
    assert_eq!(rows[3..5], ["Stay", "Stop the task and quit"]);
    assert_eq!(
        note(&mut app),
        "A background task is still running, and quitting stops it"
    );
    // Nothing else gets the keys. Enter alone stays, and so does Esc
    typed(&mut app, "s");
    assert_eq!(draft(&app), "");
    key(&mut app, KeyCode::Enter);
    assert!(!app.exit && app.quitting.is_none());
    ctrl_c(&mut app);
    key(&mut app, KeyCode::Esc);
    assert!(!app.exit && app.quitting.is_none());
    // Leaving the thread would stop it too
    send(&mut app, "/new");
    assert_eq!(
        app.toast.text(),
        Some(
            "A background task is still running, and leaving this thread would stop it. Wait until it is done, or \
             stop it in /tasks"
        )
    );
    ctrl_c(&mut app);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Enter);
    assert!(app.exit);
    let id = app.thread.unwrap().0;
    assert_eq!(
        app.leave(End::Cancelled),
        Some(says_goodbye(&store, id, false))
    );
    let resumed = session::open(&store, id).unwrap();
    let again = threaded_app(scripted(&[]), &store, Some(resumed));
    assert!(
        again
            .messages
            .dump()
            .iter()
            .any(|m| m.contains("■ task 1 was stopped because capy was closed"))
    );
}

#[test]
fn a_lost_connection_does_not_leave_old_messages_and_tasks_on_the_screen() {
    let gates = Gates::new();
    let shared = Shared::new(
        &[
            json!({"events": [bash(&gates.command("a", "done"), true)]}),
            waits_for(&gates.path("go")),
            says("Queued."),
            says("Ended."),
        ],
        true,
    );
    let mut app = shared.app();
    send(&mut app, "go");
    sees(&mut app, "Half of it");
    until(&mut app, "the task", |app| app.tasks.len() == 1);
    typed(&mut app, "later");
    key(&mut app, KeyCode::Tab);
    assert!(text(&mut app).contains("queued 1  later"));
    shared.cut();
    until(&mut app, "the cut", |app| app.link != LinkState::Up);
    gates.open("go");
    gates.open("done");
    std::thread::sleep(Duration::from_millis(500));
    shared.mend();
    sees(&mut app, "Queued.");
    sees(&mut app, "✓ task 1 finished");
    finish_turn(&mut app);
    until(&mut app, "nothing", |app| {
        app.tasks.is_empty() && app.queue.is_empty()
    });
}

#[test]
fn small_screens_and_wide_characters() {
    let mut app = App::new().unwrap();
    app.running = Some(RunningTurn::default());
    app.queue = (1..=9)
        .map(|id| WaitingMessage {
            id,
            mode: WaitMode::Queue,
            shown: "把第一帧做成缩略图 and more".repeat(9),
            held: false,
        })
        .collect();
    // Five of them on a large screen; the messages keep three rows on a small one
    let rows = on_screen(&mut app, 40, 30);
    assert_eq!(rows.iter().filter(|row| row.contains("queued ")).count(), 5);
    assert!(rows.iter().any(|row| row.contains("↑ edit last · 4 more")));
    let rows = on_screen(&mut app, 40, 10);
    assert_eq!(
        rows.iter().position(|row| row.contains("queued 9")),
        Some(3)
    );
    assert!(rows[4].contains("↑ edit last"), "{rows:#?}");
    for width in 1..45 {
        for height in 1..16 {
            on_screen(&mut app, width, height);
        }
    }
    // The model's name in the corner drops its effort, then goes
    let top = |app: &mut App, width| {
        let rows = on_screen(app, width, 24);
        rows.into_iter().rfind(|row| row.starts_with('╭')).unwrap()
    };
    assert!(top(&mut app, 80).ends_with("─ deepseek flash high ─╮"));
    assert_eq!(top(&mut app, 20), "╭─ deepseek flash ─╮");
    assert!(!top(&mut app, 19).contains("deepseek"));
}

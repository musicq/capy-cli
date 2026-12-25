//! The sandbox on the screen: the question for access, the page, the border, `/allow`

use std::cell::RefCell;
use std::path::PathBuf;

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use super::tests::*;
use super::*;
use crate::agent::AgentEvent;
use crate::llm::ToolCall;
use crate::sandbox::{Facts, Sandbox, Until};
use crate::tools::AccessRequest;
use ratatui::crossterm::event::KeyCode;

thread_local! {
    static SANDBOX: RefCell<Sandbox> = RefCell::new(Sandbox::none());
}

/// The one for sessions that an App starts on this test's thread
pub(super) fn sandbox() -> Sandbox {
    SANDBOX.with_borrow(Clone::clone)
}

struct World {
    app: App,
    home: PathBuf,
    dir: tempfile::TempDir,
}

fn world() -> World {
    world_in("p")
}

fn world_in(project: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap().join("home");
    for folder in [
        "p",
        "Documents",
        ".taskly",
        "a very/long path/to some/folder",
    ] {
        std::fs::create_dir_all(home.join(folder)).unwrap();
    }
    std::fs::write(home.join(".taskly/token"), "planted").unwrap();
    let facts = Facts {
        homes: vec![home.clone()],
        capy: vec![home.join(".capy")],
        ..Facts::default()
    };
    std::fs::create_dir(home.join(".capy")).unwrap();
    SANDBOX.set(Sandbox::pretended(&home.join(project), facts));
    let app = App::new().unwrap();
    SANDBOX.set(Sandbox::none());
    World { app, home, dir }
}

type Answer = oneshot::Receiver<Result<String, String>>;

fn ask_for(app: &mut App, tx: &UnboundedSender<AgentEvent>, what: &str, write: bool) -> Answer {
    let reason = "The tests in tests/live need it.";
    let (reply, answer) = oneshot::channel();
    tx.send(AgentEvent::Access {
        call: ToolCall {
            id: "a1".into(),
            name: "request_access".into(),
            arguments: serde_json::json!({"what": what, "reason": reason}),
        },
        request: AccessRequest {
            what: what.into(),
            write,
            reason: Some(reason.into()),
        },
        reply,
    })
    .unwrap();
    pump(app);
    answer
}

fn line(app: &mut App, text: &str) {
    typed(app, text);
    key(app, KeyCode::Enter);
    pump(app);
}

/// What a name opens isn't always the same, so the panel says it
#[test]
fn the_panel_says_which_keys_ssh_would_use() {
    let World {
        mut app,
        home,
        dir: _dir,
    } = world();
    std::fs::create_dir(home.join(".ssh")).unwrap();
    let key = "-----BEGIN PRIVATE KEY-----\nmade-up\n";
    std::fs::write(home.join(".ssh/id_rsa"), key).unwrap();
    let tx = start_turn(&mut app);
    let _answer = ask_for(&mut app, &tx, "ssh", false);
    let text = screen(&mut app, 80, 24).join("\n");
    assert!(text.contains("◆ Use ssh"), "{text}");
    assert!(
        text.contains("opens: ~/.ssh/id_rsa, in an agent that capy starts"),
        "{text}"
    );
}

#[test]
fn the_panel_asks_and_its_answers_open_for_so_long() {
    for (code, until) in [
        ('y', Some(Until::Once)),
        ('t', Some(Until::Thread)),
        ('p', Some(Until::Project)),
        ('n', None),
    ] {
        let World {
            mut app, dir: _dir, ..
        } = world();
        let tx = start_turn(&mut app);
        let mut answer = ask_for(&mut app, &tx, "~/.taskly/token", false);
        let text = screen(&mut app, 80, 24).join("\n");
        for shown in [
            " capy asks for access ",
            "◆ Read ~/.taskly/token",
            "capy says: The tests in tests/live need it.",
            "› Once, until this reply ends (y)",
            "  In this thread (t)",
            "  In this project (p)",
            "  No (n)",
            "↑↓ choose · Enter confirm · n / Esc no",
        ] {
            assert_eq!(text.matches(shown).count(), 1, "{shown}: {text}");
        }
        // Not one of the answers
        key(&mut app, KeyCode::Char('a'));
        assert!(answer.try_recv().is_err() && app.is_asking());
        key(&mut app, KeyCode::Char(code));
        pump(&mut app);
        let result = answer.try_recv().unwrap();
        assert_eq!(result.is_ok(), until.is_some(), "{result:?}");
        assert!(!app.is_asking());
        // The reply goes on, also after a no
        assert!(app.running.is_some());
        let open = app
            .sandbox
            .clone()
            .map(|info| info.open)
            .unwrap_or_default();
        assert_eq!(open.first().map(|opening| opening.until), until);
    }
}

#[test]
fn without_a_project_there_is_nothing_to_open_for_it() {
    let World {
        mut app, dir: _dir, ..
    } = world_in("");
    let text = screen(&mut app, 80, 24).join(" ");
    assert!(text.contains("No project here"), "{text}");
    let tx = start_turn(&mut app);
    let _answer = ask_for(&mut app, &tx, "~/.taskly/token", true);
    let text = screen(&mut app, 80, 24).join("\n");
    assert!(text.contains("◆ Write ~/.taskly/token"), "{text}");
    assert!(!text.contains("In this project"), "{text}");
}

/// A panel that comes up while somebody writes gets none of their keys
#[test]
fn what_is_being_typed_is_no_answer() {
    let World {
        mut app, dir: _dir, ..
    } = world();
    let tx = start_turn(&mut app);
    typed(&mut app, "wh");
    let mut answer = ask_for(&mut app, &tx, "~/.taskly/token", false);
    typed(&mut app, "y not");
    key(&mut app, KeyCode::Enter);
    key(&mut app, KeyCode::Esc);
    assert!(answer.try_recv().is_err() && app.is_asking());
    assert_eq!(draft(&app), "why not");
    // A moment later it is an answer
    app.typed = Instant::now().checked_sub(TYPING);
    key(&mut app, KeyCode::Char('y'));
    pump(&mut app);
    assert!(answer.try_recv().unwrap().is_ok());
    assert_eq!(draft(&app), "why not");
    // The same for a risky command
    typed(&mut app, "s");
    let mut answer = ask(&mut app, &tx, "bash");
    typed(&mut app, "ny");
    assert!(answer.try_recv().is_err() && app.is_asking());
}

#[test]
fn a_long_path_and_docker_are_told_in_full() {
    let World {
        mut app,
        home,
        dir: _dir,
    } = world();
    let long = home.join("a very/long path/to some/folder");
    let tx = start_turn(&mut app);
    let _answer = ask_for(&mut app, &tx, long.to_str().unwrap(), false);
    let text = screen(&mut app, 34, 24).join("\n");
    assert!(text.contains("◆ Read") && text.contains("folder"), "{text}");
    assert!(text.contains("No (n)"), "{text}");
    let World {
        mut app, dir: _dir, ..
    } = world();
    let tx = start_turn(&mut app);
    let _answer = ask_for(&mut app, &tx, "docker", false);
    let text = screen(&mut app, 100, 24).join("\n");
    assert!(text.contains("◆ Use docker"), "{text}");
    assert!(
        text.contains("Careful: through Docker, commands can reach every file"),
        "{text}"
    );
}

#[test]
fn allow_opens_and_the_page_closes_again() {
    let World {
        mut app, dir: _dir, ..
    } = world();
    assert!(!bottom(&mut app).contains("no sandbox"));
    line(&mut app, "/allow ~/Documents write project");
    assert_eq!(
        app.toast.text(),
        Some("Open in this project: ~/Documents (write) · /sandbox")
    );
    line(&mut app, "/allow ssh");
    assert_eq!(
        app.toast.text(),
        Some("Open in this thread: ssh · /sandbox")
    );
    line(&mut app, "/allow ~/.capy");
    assert_eq!(app.toast.text(), Some("capy's own folder can't be opened"));
    ctrl_u(&mut app);
    line(&mut app, "/allow ~/none");
    assert_eq!(app.toast.text(), Some("There is no ~/none"));
    ctrl_u(&mut app);

    // Without anything it shows what is open
    line(&mut app, "/allow");
    assert_eq!(page(&mut app).as_deref(), Some("Sandbox"));
    let text = modal(&mut app).join("\n");
    for shown in [
        "On · commands stay inside ~/p",
        "Open besides this project",
        "this thread",
        "this project",
        "Closed: the rest of your home folder, keys, Docker, other apps",
        "Not covered: the network",
        "D close it",
        "O turn off for this thread",
    ] {
        assert!(text.contains(shown), "{shown}: {text}");
    }
    let open = |app: &App| app.sandbox.as_ref().unwrap().open.len();
    assert_eq!(open(&app), 2);
    key(&mut app, KeyCode::Down);
    key(&mut app, KeyCode::Char('d'));
    pump(&mut app);
    assert_eq!(open(&app), 1);
    assert_eq!(app.sandbox.as_ref().unwrap().open[0].what, "ssh");
    key(&mut app, KeyCode::Char('D'));
    pump(&mut app);
    assert!(modal(&mut app).join("\n").contains("Nothing else is open"));
}

/// All files are opened only by saying so twice
#[test]
fn the_whole_home_folder_needs_a_second_time() {
    let World {
        mut app, dir: _dir, ..
    } = world();
    line(&mut app, "/allow ~");
    let text = app.toast.text().unwrap();
    assert!(
        text.starts_with("That opens all your files but keys"),
        "{text}"
    );
    ctrl_u(&mut app);
    // Something else in between
    line(&mut app, "/allow ~ write");
    assert!(app.toast.text().unwrap().starts_with("That opens all"));
    ctrl_u(&mut app);
    line(&mut app, "/allow ~ write");
    assert_eq!(
        app.toast.text(),
        Some("Open in this thread: ~ (write) · /sandbox")
    );
}

#[test]
fn switched_off_is_on_the_border_beside_the_usage_and_the_model() {
    let World {
        mut app, dir: _dir, ..
    } = world();
    line(&mut app, "/sandbox off");
    assert_eq!(
        app.toast.text(),
        Some("Sandbox off in this thread: commands can reach all your files")
    );
    for width in [100, 60, 40] {
        let row = bottom(&mut app_at(&mut app, width));
        assert!(row.contains(" no sandbox "), "{width}: {row}");
        assert!(row.contains("deepseek"), "{width}: {row}");
    }
    line(&mut app, "/sandbox");
    assert!(modal(&mut app).join("\n").contains("Off in this thread"));
    key(&mut app, KeyCode::Char('o'));
    pump(&mut app);
    assert!(modal(&mut app).join("\n").contains("On · commands stay"));
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Esc);
    assert!(!bottom(&mut app).contains("no sandbox"));
    line(&mut app, "/sandbox maybe");
    assert!(app.sandbox.as_ref().unwrap().state == crate::sandbox::State::On);
}

/// The rows of the input box's top border
fn bottom(app: &mut impl Drawn) -> String {
    app.rows()
        .into_iter()
        .rfind(|row| row.starts_with('╭'))
        .unwrap()
}

trait Drawn {
    fn rows(&mut self) -> Vec<String>;
}

impl Drawn for App {
    fn rows(&mut self) -> Vec<String> {
        screen(self, 80, 24)
    }
}

struct At<'a>(&'a mut App, u16);

fn app_at(app: &mut App, width: u16) -> At<'_> {
    At(app, width)
}

impl Drawn for At<'_> {
    fn rows(&mut self) -> Vec<String> {
        screen(self.0, self.1, 24)
    }
}

fn ctrl_u(app: &mut App) {
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};
    app.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
}

/// At every size there is an answer to see, and nothing panics
#[test]
fn the_panel_and_the_page_fit_any_screen() {
    let World {
        mut app, dir: _dir, ..
    } = world();
    line(&mut app, "/allow ~/Documents write");
    line(&mut app, "/allow $PATH always");
    let draw = |app: &mut App, width, height| {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| app.render(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        let cells = buffer.content.iter().map(|cell| cell.symbol());
        cells.collect::<String>()
    };
    line(&mut app, "/sandbox");
    for width in [20, 34, 50, 80, 120] {
        for height in [5, 9, 14, 24, 50] {
            draw(&mut app, width, height);
        }
    }
    assert!(draw(&mut app, 58, 24).contains("O turn off · Esc back"));
    key(&mut app, KeyCode::Esc);
    key(&mut app, KeyCode::Esc);
    let tx = start_turn(&mut app);
    let _answer = ask_for(&mut app, &tx, "~/.taskly/token", false);
    for width in [34, 50, 80, 120] {
        for height in [10, 14, 24, 50] {
            let text = draw(&mut app, width, height);
            assert!(
                text.contains("Once") && text.contains("No (n)"),
                "{width}x{height}"
            );
        }
    }
}

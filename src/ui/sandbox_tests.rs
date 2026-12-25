//! The sandbox on the screen: the question for access, the page, the border, `/allow`

use std::cell::RefCell;

use ratatui::Terminal;
use ratatui::backend::TestBackend;

use super::tests::*;
use super::*;
use crate::sandbox::{Facts, Sandbox};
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
    World { app, dir }
}

fn line(app: &mut App, text: &str) {
    typed(app, text);
    key(app, KeyCode::Enter);
    pump(app);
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
fn the_page_fits_any_screen() {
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
}

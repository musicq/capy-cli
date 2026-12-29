//! capy calls the user: the window's title and notifications (docs/design/production.md, section 8).

use super::*;

/// The titles that capy set, in order
fn titles(output: &str) -> Vec<String> {
    let after = output.split("\x1b]2;").skip(1);
    let titles = after.map(|rest| rest.split_once('\x1b').unwrap().0.to_string());
    titles.collect()
}

fn output(tui: &Tui) -> String {
    String::from_utf8_lossy(&tui.output.lock().unwrap()).into_owned()
}

fn wait_for_title(tui: &Tui, title: &str) {
    wait_for(title, || {
        let titles = titles(&output(tui));
        (titles.last().map(String::as_str) == Some(title)).then_some(())
    });
}

/// The model wants to run this command, and capy asks. No ends the turn
fn asking(command: &str) -> Value {
    let arguments = json!({"command": command});
    json!({"events": [{"tool_call": {"id": "c1", "name": "bash", "arguments": arguments}}]})
}

#[test]
fn the_title_says_what_the_thread_does_and_goes_away_with_capy() {
    let sandbox = Sandbox::new(&[]);
    let go = sandbox.path("go");
    let mut reply = asking("git push origin main");
    let events = reply["events"].as_array_mut().unwrap();
    events.insert(0, json!({"wait_for_file": go}));
    sandbox.script(&[reply]);
    let mut tui = sandbox.tui(&[]);
    wait_for_title(&tui, "capy · work");
    tui.send("push it");
    wait_for_title(&tui, "working · work");
    std::fs::write(&go, "").unwrap();
    wait_for_title(&tui, "needs you · work");
    tui.press("n");
    wait_for_title(&tui, "capy · work");
    let bytes = tui.output.clone();
    tui.quit();
    let output = String::from_utf8_lossy(&bytes.lock().unwrap()).into_owned();
    // Each only once, however often the screen was drawn. The folder's name is for terminals that can't bring the old
    // title back
    let expected = [
        "capy · work",
        "working · work",
        "needs you · work",
        "capy · work",
        "work",
    ];
    let mut titles = titles(&output);
    // The "no" ends the turn, and what is between them may be over before it is drawn
    if titles.get(3).is_some_and(|title| title == "working · work") {
        titles.remove(3);
    }
    assert_eq!(titles, expected);
    assert_eq!(output.matches("\x1b[22;2t").count(), 1);
    assert_eq!(output.matches("\x1b[23;2t").count(), 1);
}

/// What the terminal reports when another window or tab comes to the front
const AWAY: &str = "\x1b[O";

/// The notifications in this output. The bell is one without a text
fn notifications(output: &str) -> Vec<String> {
    let texts = output.split("\x1b]9;").skip(1);
    let mut all: Vec<String> = texts
        .map(|rest| rest.split_once("\x1b\\").unwrap().0.to_string())
        .collect();
    all.extend(output.matches('\x07').map(|_| String::new()));
    all
}

/// The notifications of capy in this terminal when it asks something
fn when_asked(command: &str, terminal: &str, reports: &str) -> Vec<String> {
    let sandbox = Sandbox::new(&[asking(command)]);
    let mut capy = sandbox.capy(&[]);
    capy.env("TERM_PROGRAM", terminal);
    let mut tui = Tui::start(capy);
    tui.shows("switch model");
    tui.press(reports);
    tui.send("push it");
    wait_for_title(&tui, "needs you · work");
    tui.press("n");
    wait_for_title(&tui, "capy · work");
    let bytes = tui.output.clone();
    tui.quit();
    notifications(&String::from_utf8_lossy(&bytes.lock().unwrap()))
}

#[test]
fn a_question_calls_somebody_who_is_in_another_window() {
    // A command can have anything in it
    let command = "git push origin main\x1b]2;evil\x07\u{9c}\nls";
    let text = "work needs you: git push origin main]2;evil …";
    assert_eq!(when_asked(command, "ghostty", AWAY), [text]);
    // A terminal that isn't known to show texts
    assert_eq!(when_asked(command, "Apple_Terminal", AWAY), [""]);
}

#[test]
fn a_question_calls_nobody_who_is_there() {
    let command = "git push origin main";
    assert_eq!(when_asked(command, "ghostty", ""), [""; 0]);
    let back = format!("{AWAY}\x1b[I");
    assert_eq!(when_asked(command, "ghostty", &back), [""; 0]);
}

#[test]
fn no_title_when_the_config_says_so() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    fs::create_dir_all(&sandbox.home).unwrap();
    fs::write(sandbox.home.join("config.toml"), "[tui]\ntitle = false\n").unwrap();
    let mut tui = sandbox.tui(&[]);
    tui.send("hello");
    tui.shows("Hi.");
    let bytes = tui.output.clone();
    tui.quit();
    let output = String::from_utf8_lossy(&bytes.lock().unwrap()).into_owned();
    for part in ["\x1b]2;", "\x1b[22;2t", "\x1b[23;2t"] {
        assert!(!output.contains(part), "{part:?}");
    }
}

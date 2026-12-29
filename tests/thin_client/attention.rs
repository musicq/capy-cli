//! capy calls the user: the window's title (docs/design/production.md, section 8).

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

/// The model runs this command, which capy asks about, and then ends
fn asking(command: &str) -> [Value; 2] {
    let arguments = json!({"command": command});
    [
        json!({"events": [{"tool_call": {"id": "c1", "name": "bash", "arguments": arguments}}]}),
        says("Pushed."),
    ]
}

#[test]
fn the_title_says_what_the_thread_does_and_goes_away_with_capy() {
    let sandbox = Sandbox::new(&asking("git push origin main"));
    let mut tui = sandbox.tui(&[]);
    wait_for_title(&tui, "capy · work");
    tui.send("push it");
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
        "working · work",
        "capy · work",
        "work",
    ];
    assert_eq!(titles(&output), expected);
    assert_eq!(output.matches("\x1b[22;2t").count(), 1);
    assert_eq!(output.matches("\x1b[23;2t").count(), 1);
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

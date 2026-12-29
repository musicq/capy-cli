//! `capy "fix the test"`: the TUI opens and sends it (docs/design/production.md, section 6).

use super::*;

const READY: &str = "Ask anything, or type / for commands";

#[test]
fn a_message_on_the_command_line_is_sent_when_the_tui_opens() {
    let sandbox = Sandbox::new(&[says("On it."), says("Those too."), says("All of it.")]);
    let mut tui = sandbox.tui(&["fix the test"]);
    tui.shows("▎ fix the test");
    tui.shows("On it.");
    let id = sandbox.thread();
    tui.shows(READY);
    tui.quit();

    // In the thread from before, by both names
    let mut tui = sandbox.tui(&["-c", "and the docs"]);
    tui.shows("On it.");
    tui.shows("▎ and the docs");
    tui.shows("Those too.");
    tui.shows(READY);
    tui.quit();
    let mut tui = sandbox.tui(&["-r", &id, "and the rest"]);
    tui.shows("Those too.");
    tui.shows("▎ and the rest");
    tui.shows("All of it.");
    tui.shows(READY);
    tui.quit();
    assert_eq!(sandbox.thread(), id);
}

#[test]
fn a_message_for_a_thread_that_is_replying_goes_into_the_reply() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("go")}, {"text": " and the rest."}]}),
        json!({"expect": {"last_user_contains": "the docs too"}, "events": [{"text": "Both done."}]}),
    ]);
    let mut tui = sandbox.tui(&["fix the test"]);
    tui.shows("Half of it");
    tui.quit();
    let mut tui = sandbox.tui(&["-c", "the docs too"]);
    tui.shows("Half of it");
    tui.shows("the docs too");
    sandbox.open("go");
    tui.shows("Both done.");
    tui.shows(READY);
    tui.quit();
}

#[test]
fn with_the_list_of_threads_the_chosen_one_gets_the_message() {
    let sandbox = Sandbox::new(&[says("On it."), says("Those too.")]);
    let mut tui = sandbox.tui(&["fix the test"]);
    tui.shows("On it.");
    tui.shows(READY);
    tui.quit();

    // Nothing chosen: it isn't sent, and not lost
    let mut tui = Tui::start(sandbox.capy(&["-r", "and the docs"]));
    tui.shows("fix the test");
    tui.press("\x1b");
    tui.until("the message in the input box", |text| {
        text.contains("and the docs") && !text.contains("▎ and the docs")
    });
    drop(tui);

    let mut tui = Tui::start(sandbox.capy(&["-r", "and the docs"]));
    tui.shows("fix the test");
    tui.press("\r");
    tui.shows("▎ and the docs");
    tui.shows("Those too.");
    tui.quit();
}

#[test]
fn one_word_is_not_sent() {
    let sandbox = Sandbox::new(&[]);
    let refused = |args: &[&str]| {
        let output = sandbox.capy(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2), "{args:?}");
        stderr(&output)
    };
    assert_eq!(
        refused(&["thread"]),
        "capy: no command \"thread\". Did you mean \"capy threads\"? To send it as a message: capy -- thread\n"
    );
    assert_eq!(
        refused(&["fix", "the", "test"]),
        "capy: a message needs quotes: capy \"fix the test\"\n"
    );
    // This one would be sent, if there were a terminal
    assert!(refused(&["--", "thread"]).contains("needs a terminal"));
    assert!(!sandbox.home.join("threads").exists());
}

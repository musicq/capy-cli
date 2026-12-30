//! The input box besides typing (docs/design/production.md, section 10).

use super::*;

const READY: &str = "Ask anything, or type / for commands";

#[test]
fn an_at_lists_the_files_and_the_model_gets_the_path() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"expect": {"last_user_text": "look at @\"src/my file.rs\" please"}, "events": [{"text": "I did."}]}),
    ]);
    fs::create_dir(sandbox.work.join("src")).unwrap();
    fs::write(sandbox.work.join("src/my file.rs"), "").unwrap();
    let mut tui = sandbox.tui(&[]);
    tui.press("look at @");
    tui.shows("─ Files ─");
    tui.shows("src/");
    tui.press("myf");
    tui.shows("src/my file.rs");
    tui.press("\t");
    tui.shows("look at @\"src/my file.rs\"");
    tui.press("please\r");
    tui.shows("I did.");
    tui.shows(READY);
    tui.quit();
}

/// capy with a script as the editor. The script gets the file as `$2`, after an argument of its own, and `$DIR` is the
/// test's folder
fn with_editor(sandbox: &Sandbox, script: &str) -> Command {
    let file = sandbox.path("editor.sh");
    fs::write(
        &file,
        format!("DIR='{}'\n{script}", sandbox.dir.path().display()),
    )
    .unwrap();
    fs::create_dir_all(sandbox.path("tmp")).unwrap();
    let mut capy = sandbox.capy(&[]);
    capy.env("VISUAL", format!("sh '{}' --wait", file.display()));
    capy.env("EDITOR", "false");
    capy.env("TMPDIR", sandbox.path("tmp"));
    capy
}

/// Says that it runs, and goes on when the test says so
const WAITS: &str = "touch \"$DIR/runs\"; while [ ! -e \"$DIR/done\" ]; do sleep 0.02; done\n";

fn open(capy: Command) -> Tui {
    let mut tui = Tui::start(capy);
    tui.shows("switch model");
    tui
}

fn runs(sandbox: &Sandbox) {
    wait_for("the editor", || sandbox.path("runs").exists().then_some(()));
}

fn nothing_stays(sandbox: &Sandbox) {
    let left = fs::read_dir(sandbox.path("tmp")).unwrap().count();
    assert_eq!(left, 0);
}

#[test]
fn ctrl_g_opens_the_message_in_the_editor_while_the_reply_goes_on() {
    let sandbox = Sandbox::new(&[]);
    sandbox.script(&[
        json!({"events": [{"text": "Half of it"}, {"wait_for_file": sandbox.path("go")}, {"text": " and the rest."}]}),
    ]);
    let script = format!("cp \"$2\" \"$DIR/got\"; {WAITS} printf 'from the\\neditor\\n' > \"$2\"");
    let mut tui = open(with_editor(&sandbox, &script));
    tui.send("begin");
    tui.shows("Half of it");
    tui.press("a draft\x07");
    runs(&sandbox);
    assert_eq!(
        fs::read_to_string(sandbox.path("got")).unwrap(),
        "a draft\n"
    );
    // The editor has the terminal as the shell has it, and doesn't read this
    tui.press("for the editor\r");
    sandbox.open("go");
    let id = sandbox.thread();
    wait_for("the end of the turn", || {
        let journal = sandbox.journal(&id);
        journal
            .iter()
            .any(|record| record["type"] == "turn_ended")
            .then_some(())
    });
    sandbox.open("done");
    tui.shows("Half of it and the rest.");
    tui.shows("from the editor");
    let text = tui.text();
    assert!(
        !text.contains("for the editor") && !text.contains("a draft"),
        "{text}"
    );
    nothing_stays(&sandbox);
    // Back to the text from before
    tui.press("\x1a\x1a");
    tui.shows("a draft");
    tui.quit();
}

#[test]
fn an_editor_that_fails_changes_nothing_and_ctrl_c_is_its_own() {
    let sandbox = Sandbox::new(&[]);
    let script = format!("trap 'exit 3' INT; echo lost > \"$2\"; {WAITS}");
    let mut tui = open(with_editor(&sandbox, &script));
    tui.press("a draft\x07");
    runs(&sandbox);
    tui.press("\x03");
    tui.shows("The editor ended with exit code 3. Your message is as it was");
    tui.shows("a draft");
    nothing_stays(&sandbox);
    tui.quit();

    let mut capy = with_editor(&sandbox, "");
    capy.env("VISUAL", "").env("EDITOR", "no-such-editor -w");
    let mut tui = open(capy);
    tui.press("a draft\x07");
    tui.shows("Couldn't start the editor `no-such-editor -w`.");
    tui.shows("a draft");
    nothing_stays(&sandbox);
    tui.quit();
}

/// As Vim: Ctrl+C ends only what it is doing
#[test]
fn an_editor_that_goes_on_after_ctrl_c_counts() {
    let sandbox = Sandbox::new(&[]);
    let script = format!(
        "trap 'touch \"$DIR/pressed\"' INT; {WAITS} printf 'from the\\neditor\\n' > \"$2\""
    );
    let mut tui = open(with_editor(&sandbox, &script));
    tui.press("a draft\x07");
    runs(&sandbox);
    tui.press("\x03");
    wait_for("Ctrl+C", || sandbox.path("pressed").exists().then_some(()));
    sandbox.open("done");
    tui.shows("from the editor");
    nothing_stays(&sandbox);
    tui.quit();
}

#[test]
fn a_command_of_the_users_own_runs_in_their_environment() {
    let sandbox = Sandbox::new(&[]);
    let file = sandbox.work.join("notes.txt");
    let write = json!({"path": file, "content": "first\nsecond\nthird\n"});
    sandbox.script(&[
        json!({"events": [{"tool_call": {"id": "w", "name": "write_file", "arguments": write}}]}),
        json!({"events": [{"text": "Written."}]}),
        json!({"expect": {"last_user_text": "and now?"}, "events": [{"text": "I saw it."}]}),
    ]);
    let mut capy = sandbox.capy(&[]);
    // The background process is started by another capy, so it doesn't have this
    capy.env("ONLY_HERE", "from my terminal");
    let mut tui = open(capy);
    tui.send("write notes");
    tui.shows("Written.");
    tui.shows(READY);

    tui.press("!");
    tui.shows("! Run a command yourself");
    tui.press("echo \"$ONLY_HERE\"; echo mine >> notes.txt; ls nowhere\r");
    tui.shows("from my terminal");
    tui.shows("✗ exit code");
    let id = sandbox.thread();
    let told = |kind: &str| {
        let journal = sandbox.journal(&id);
        let of_kind = journal.into_iter().filter(|record| record["type"] == kind);
        of_kind.collect::<Vec<_>>()
    };
    let ran = wait_for("the command in the thread", || told("user_command").pop());
    let output = ran["output"].as_str().unwrap();
    assert!(output.starts_with("from my terminal\n"), "{ran}");
    tui.send("and now?");
    tui.shows("I saw it.");
    tui.shows(READY);
    let messages = told("user_message");
    let is_about_it = |message: &serde_json::Value| message.to_string().contains("$ echo ");
    assert!(messages.iter().any(is_about_it), "{messages:?}");

    // A second one is stopped with Esc, and Up brings it back
    tui.press("!echo begin; sleep 60\r");
    tui.shows("└ begin");
    tui.shows("✻ running");
    tui.press("\x1b");
    tui.shows("✗ stopped by the user");
    tui.press("\x1b[A");
    tui.until("the command in the box", |text| {
        text.matches("! echo begin; sleep 60").count() == 2
    });
    tui.press("\x15\x15");
    tui.quit();
}

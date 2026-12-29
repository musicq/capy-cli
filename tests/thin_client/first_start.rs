//! The first start (docs/design/production.md, section 6): no key, no config, and nobody has typed anything.

use super::*;

/// capy with its real models. Nothing here sends a message to one
fn capy(sandbox: &Sandbox, args: &[&str]) -> Command {
    let mut command = sandbox.capy(args);
    // No `ant` that the developer may have
    command
        .env_remove("CAPY_TEST_LLM_SCRIPT")
        .env("PATH", "/usr/bin:/bin");
    command
}

#[test]
fn without_a_key_the_start_screen_says_how_to_get_one() {
    let sandbox = Sandbox::new(&[]);
    let mut tui = Tui::start(capy(&sandbox, &[]));
    tui.shows("capy needs a key for a model. Set one of these, then start capy again:");
    tui.shows("export DEEPSEEK_API_KEY=… from platform.deepseek.com/api_keys");
    tui.shows("export ANTHROPIC_API_KEY=… from platform.claude.com/settings/keys");
    assert_eq!(tui.quit(), "");

    // The config names a model without one, and another has one
    let mut command = capy(&sandbox, &[]);
    fs::create_dir_all(&sandbox.home).unwrap();
    let config = "model = 'deepseek/deepseek-v4-pro'\n";
    fs::write(sandbox.home.join("config.toml"), config).unwrap();
    command.env("ANTHROPIC_API_KEY", "made-up");
    let mut tui = Tui::start(command);
    tui.shows("/model anthropic/claude-opus-5-6 works now: capy found a key for it.");
    tui.press("/model anthropic/claude-opus-5-6\r");
    tui.until("no help", |text| {
        text.contains("Switched to") && !text.contains("has no key")
    });
    assert_eq!(tui.quit(), "");
}

#[test]
fn nobody_claims_that_a_key_is_missing_when_there_is_another_way() {
    let sandbox = Sandbox::new(&[]);
    let bin = sandbox.path("bin");
    fs::create_dir(&bin).unwrap();
    let ant = bin.join("ant");
    let asked = sandbox.path("asked");
    fs::write(&ant, format!("#!/bin/sh\ntouch {}\n", asked.display())).unwrap();
    fs::set_permissions(&ant, fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", bin.display());
    let mut command = capy(&sandbox, &[]);
    command.env("PATH", &path);
    let mut tui = Tui::start(command);
    tui.shows("After ant auth login Claude needs none: /model anthropic/claude-opus-5-6");
    tui.press("/model anthropic/claude-opus-5-6\r");
    tui.until("no help", |text| {
        text.contains("Switched to") && !text.contains("has no key") && !text.contains("export")
    });
    assert_eq!(tui.quit(), "");
    assert!(!asked.exists());
}

#[test]
fn a_message_without_a_key_says_what_to_do_and_that_works() {
    let sandbox = Sandbox::new(&[]);
    let mut tui = Tui::start(capy(&sandbox, &[]));
    tui.shows("capy needs a key for a model.");
    tui.send("hi");
    tui.shows("no API key for deepseek/deepseek-flash. Set DEEPSEEK_API_KEY");
    // The help above it has gone
    tui.until("only the error", |text| !text.contains("capy needs a key"));
    let id = sandbox.thread();
    tui.quit();
    // "Then start capy again": the thread's old process would still have no key
    wait_for("the end of the process", || {
        sandbox.info(&id).is_none().then_some(())
    });
    let mut command = capy(&sandbox, &["-c"]);
    command.env("DEEPSEEK_API_KEY", "made-up");
    let mut tui = Tui::start(command);
    tui.shows("no API key for deepseek/deepseek-flash");
    tui.press("/config\r");
    tui.shows("env DEEPSEEK_API_KEY");
    tui.press("\x1b");
    tui.press("\x1b");
    tui.quit();
}

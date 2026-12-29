//! A mistake in ~/.capy/config.toml (docs/design/production.md, section 5).

use super::*;

impl Sandbox {
    fn config(&self, text: &str) {
        fs::create_dir_all(&self.home).unwrap();
        fs::write(self.home.join("config.toml"), text).unwrap();
    }

    /// How capy names the file
    fn config_path(&self) -> String {
        self.home.join("config.toml").display().to_string()
    }

    fn threads(&self) -> usize {
        fs::read_dir(self.home.join("threads")).map_or(0, |entries| entries.count())
    }
}

#[test]
fn a_mistake_in_the_config_stops_the_start_before_anything_happens() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    sandbox.config("[threads]\npersist = 'SECRET'\n");
    let problem = format!(
        "capy: {}, line 2: threads.persist has to be true or false",
        sandbox.config_path()
    );
    for args in [&[][..], &["-c"], &["-r"], &["attach", "0123"]] {
        let mut tui = Tui::start(sandbox.capy(args));
        let (code, text) = tui.ended();
        assert_eq!((code, flat(&text)), (Some(2), problem.clone()), "{args:?}");
        // The terminal wasn't taken over for it
        assert!(!tui.output.lock().unwrap().contains(&b'\x1b'));
    }
    for args in [&["-p", "hi"][..], &["-p", "hi", "--detach"]] {
        let output = sandbox.capy(args).output().unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(stderr(&output).trim(), problem);
        assert_eq!(stdout(&output), "");
    }
    let left: Vec<_> = fs::read_dir(&sandbox.home)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(left, ["config.toml"]);

    // The restart after /update goes on, and says it
    let mut tui = Tui::start(sandbox.capy(&["--restore-ui", "draft"]));
    tui.shows("threads.persist has to be true or false. Using the defaults");
    tui.quit();

    // What repairs or only looks works with any file
    sandbox.run(&["--help"]);
    assert!(sandbox.run(&["threads"]).contains("No threads"));
    let prune = sandbox.capy(&["threads", "prune"]).output().unwrap();
    assert_eq!(prune.status.code(), Some(1));
    assert!(stderr(&prune).contains("No thread was removed"));
    sandbox.config("[update]\nmode = 'of'\n");
    let status = sandbox.run(&["update", "--status"]);
    let expected = "line 2: update.mode has to be one of \"auto\", \"notify\", \"off\"\n";
    assert!(status.contains(expected), "{status}");
    assert!(status.contains("mode:      off"), "{status}");
}

#[test]
fn a_new_thread_isnt_saved_when_the_config_broke_meanwhile() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    let mut tui = sandbox.tui(&[]);
    tui.send("hello");
    // The turn is over
    tui.shows("Ask anything, or type / for commands");
    assert_eq!(sandbox.threads(), 1);
    sandbox.config("[threads]\npersist = 0\n");
    tui.press("/new\r");
    tui.shows("Using the defaults, but new threads aren't saved");
    tui.send("a secret");
    tui.shows("Hi.");
    tui.shows("Ask anything, or type / for commands");
    assert_eq!(sandbox.threads(), 1);
    // Said once
    tui.press("/new\r");
    tui.until("an empty screen", |text| {
        !text.contains("a secret") && !text.contains("Using the defaults")
    });
    assert_eq!(tui.quit(), "");
}

#[test]
fn an_unknown_setting_is_one_warning_and_the_rest_counts() {
    let sandbox = Sandbox::new(&[says("Hi.")]);
    sandbox.config("foo = 'SECRET'\n[threads]\npersit = true\npersist = false\n");
    let warning = "unknown settings: foo (line 1), threads.persit (line 3, did you mean persist?)";
    let mut tui = sandbox.tui(&[]);
    tui.shows(warning);
    assert_eq!(flat(&tui.text()).matches("unknown settings").count(), 1);
    tui.press("/config\r");
    tui.shows("(exists, loaded)");
    assert!(!tui.text().contains("SECRET"));
    // Back to the palette's commands, then out of it
    tui.press("\x1b");
    tui.until("the commands", |text| !text.contains("(exists, loaded)"));
    tui.press("\x1b");
    tui.until("the start screen", |text| !text.contains("Command Palette"));
    tui.send("hello");
    tui.shows("Hi.");
    assert_eq!(tui.quit(), "");
    let output = sandbox.capy(&["-p", "hi"]).output().unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert_eq!(stderr(&output).matches(warning).count(), 1);
    assert_eq!(sandbox.threads(), 0);
}

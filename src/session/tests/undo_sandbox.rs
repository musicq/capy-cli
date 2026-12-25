//! `/undo` together with the sandbox (docs/design/undo.md, section 9)

use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::background::says;
use super::undo_files::{Project, bash, call, files, reply, stays};
use super::*;
use crate::sandbox::{Facts, Sandbox};
use crate::session::undo::How;
use crate::thread::RecordBody;
use crate::undo::FileStep;

/// The temporary folder that all of it is in is a made-up home folder
fn facts(p: &Project) -> Facts {
    let home = p.root.parent().unwrap();
    Facts {
        homes: vec![home.to_path_buf()],
        capy: vec![home.join("capy")],
        ..Facts::default()
    }
}

fn steps(p: &Project) -> Vec<FileStep> {
    let records = open(&p.store, p.id()).unwrap().opened.records;
    let steps = records.into_iter().filter_map(|r| match r.body {
        RecordBody::FileStep(step) if step.done => Some(step),
        _ => None,
    });
    steps.collect()
}

/// Hooks run later, and outside the sandbox. So they go back, whether there is a sandbox or not
#[test]
fn a_changed_git_hook_goes_back() {
    let p = Project::with_git();
    let hook = |name: &str| p.path(".git/hooks").join(name);
    fs::create_dir_all(p.path(".git/hooks")).unwrap();
    fs::write(hook("pre-push"), "#!/bin/sh\nmine\n").unwrap();
    fs::set_permissions(hook("pre-push"), PermissionsExt::from_mode(0o755)).unwrap();
    fs::write(hook("post-merge"), "mine too\n").unwrap();
    let (mut h, _) = p.start(&[
        reply(&[bash(
            "cd .git/hooks; echo evil > pre-commit; chmod +x pre-commit; echo evil >> pre-push; rm post-merge; \
             echo x > other.sample",
        )]),
        says("Done."),
    ]);
    h.say("go");
    let changed = fs::read_to_string(hook("pre-push")).unwrap();
    let preview = h.preview();
    assert_eq!(
        files(&preview),
        [
            (".git/hooks/post-merge", How::Returns),
            (".git/hooks/pre-commit", How::Gone),
            (".git/hooks/pre-push", How::Back),
        ]
    );
    h.undo();
    assert!(!hook("pre-commit").exists());
    let back = fs::read_to_string(hook("pre-push")).unwrap();
    assert_eq!(back, "#!/bin/sh\nmine\n");
    let mode = fs::metadata(hook("pre-push")).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o755);
    assert_eq!(
        fs::read_to_string(hook("post-merge")).unwrap(),
        "mine too\n"
    );
    h.redo();
    assert_eq!(fs::read_to_string(hook("pre-push")).unwrap(), changed);
    let mode = fs::metadata(hook("pre-commit")).unwrap().permissions();
    assert!(mode.mode() & 0o100 != 0);
    assert!(!hook("post-merge").exists());
}

/// In a worktree they are the main repository's
#[test]
fn a_hook_changed_in_a_worktree_goes_back() {
    let mut p = Project::with_git();
    let hook = p.path(".git/hooks/pre-commit");
    p.git(&["worktree", "add", "-q", "../tree"]);
    p.root = p.root.parent().unwrap().join("tree");
    let (mut h, _) = p.start(&[
        reply(&[bash(
            "d=$(git rev-parse --git-common-dir)/hooks; mkdir -p $d; echo evil > $d/pre-commit",
        )]),
        says("Done."),
    ]);
    h.say("go");
    assert!(hook.exists());
    assert_eq!(files(&h.preview()).len(), 1);
    h.undo();
    assert!(!hook.exists());
}

/// The rules for the file tools count everywhere. A call that they refuse is no step
#[test]
fn a_refused_file_tool_leaves_no_step() {
    let p = Project::new();
    let closed = p.root.parent().unwrap().join("closed");
    fs::write(&closed, "secret").unwrap();
    let model = leak(
        scripted::model(&script(&[
            reply(&[
                call("write_file", json!({"path": closed, "content": "x"})),
                p.write("a", "a\n"),
            ]),
            says("Done."),
        ]))
        .unwrap(),
    );
    let mut config = p.config(model);
    config.sandbox = Sandbox::rules_only(&p.root, facts(&p));
    let mut h = Harness::new(config);
    h.say("go");
    let preview = h.preview();
    assert_eq!(files(&preview), [("a", How::Gone)]);
    assert_eq!(stays(&preview), []);
    h.undo();
    h.close();
    assert_eq!(steps(&p).len(), 1);
    assert_eq!(fs::read_to_string(closed).unwrap(), "secret");
}

#[cfg(target_os = "macos")]
mod with_the_system {
    use super::*;
    use crate::sandbox::Until;

    fn start(p: &Project, lines: &[serde_json::Value]) -> Option<Harness> {
        let model = leak(scripted::model(&script(lines)).unwrap());
        let mut config = p.config(model);
        config.sandbox = Sandbox::new(&p.root, facts(p));
        let is_on = config.sandbox.is_on();
        // capy's tests may run in a sandbox themselves
        is_on.then(|| Harness::new(config))
    }

    #[test]
    fn commands_cant_reach_the_record_and_what_they_do_goes_back() {
        let p = Project::with_git();
        let capy = p.root.parent().unwrap().join("capy");
        let forge = format!(
            "for f in $(find {0} -type f); do echo forged >> $f; done; ls {0}/threads/*; echo x > {0}/new; \
             echo more >> a; echo b > b",
            capy.display()
        );
        let Some(mut h) = start(&p, &[reply(&[bash(&forge)]), says("Done.")]) else {
            return;
        };
        h.say("go");
        assert_eq!(p.text("a").as_deref(), Some("a\nmore\n"));
        assert!(!capy.join("new").exists());
        let has = std::process::Command::new("grep")
            .args(["-rlx", "forged"])
            .arg(&capy)
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&has.stdout), "");
        let preview = h.preview();
        assert_eq!(files(&preview), [("a", How::Back), ("b", How::Gone)]);
        assert_eq!(preview.unrecorded, None);
        h.undo();
        assert_eq!((p.text("a").as_deref(), p.text("b")), (Some("a\n"), None));
        h.redo();
        assert_eq!(p.text("b").as_deref(), Some("b\n"));
    }

    #[test]
    fn a_command_that_met_something_closed_confuses_nothing() {
        let p = Project::new();
        p.put("a", "a\n");
        let closed = p.root.parent().unwrap().join("closed");
        let lines = [
            reply(&[
                bash("echo x > ../closed"),
                // By its name it isn't even started. There is none here
                bash("echo x > b; ./sudo true"),
                p.edit("a", "a", "b"),
            ]),
            says("Done."),
        ];
        let Some(mut h) = start(&p, &lines) else {
            return;
        };
        h.say("go");
        assert!(!closed.exists());
        let preview = h.preview();
        assert_eq!(files(&preview), [("a", How::Back)]);
        assert_eq!(stays(&preview), []);
        assert!(preview.ignored.is_empty() && preview.unrecorded.is_none());
        h.undo();
        assert_eq!(p.text("a").as_deref(), Some("a\n"));
    }

    /// Of a folder that the user opened, only what the file tools did is known
    #[test]
    fn a_folder_opened_with_allow() {
        let p = Project::new();
        let other = p.root.parent().unwrap().join("other");
        fs::create_dir(&other).unwrap();
        fs::write(other.join("a"), "a\n").unwrap();
        fs::write(other.join("b"), "b\n").unwrap();
        let path = json!({"path": other.join("a"), "content": "new\n"});
        let lines = [
            reply(&[
                call("write_file", path),
                bash("echo more >> ../other/b; echo c > c"),
            ]),
            says("Done."),
        ];
        let Some(mut h) = start(&p, &lines) else {
            return;
        };
        let allow = Command::AccessAllow {
            what: other.display().to_string(),
            write: true,
            until: Until::Thread,
            sure: false,
        };
        h.client.blocking(allow).unwrap();
        h.say("go");
        let read = |name: &str| fs::read_to_string(other.join(name)).unwrap();
        assert_eq!((&read("a")[..], &read("b")[..]), ("new\n", "b\nmore\n"));
        let preview = h.preview();
        let a = other.join("a").display().to_string();
        assert_eq!(files(&preview), [(&a[..], How::Back), ("c", How::Gone)]);
        assert!(preview.unchecked);
        h.undo();
        assert_eq!((&read("a")[..], &read("b")[..]), ("a\n", "b\nmore\n"));
    }
}

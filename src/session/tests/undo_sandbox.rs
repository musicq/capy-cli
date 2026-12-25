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
        capy: vec![p.store.home().root().to_path_buf()],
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

#[cfg(any(target_os = "macos", target_os = "linux"))]
mod with_the_system {
    use super::*;
    use crate::sandbox::Until;

    type Start<'a> = &'a dyn Fn(&Project, &[serde_json::Value]) -> Harness;

    /// With each sandbox that works here. capy's tests may run in one themselves, and then there is none
    fn in_each(test: impl Fn(Start)) {
        let start = |p: &Project, lines: &[serde_json::Value], sandbox: Sandbox| {
            let model = leak(scripted::model(&script(lines)).unwrap());
            let mut config = p.config(model);
            config.sandbox = sandbox;
            Harness::new(config)
        };
        #[cfg(target_os = "macos")]
        if Sandbox::new(std::path::Path::new("/"), Facts::default()).is_on() {
            test(&|p, lines| start(p, lines, Sandbox::new(&p.root, facts(p))));
        }
        #[cfg(target_os = "linux")]
        for way in crate::sandbox::linux::ways() {
            eprintln!("with {}", way.name());
            test(&|p, lines| start(p, lines, Sandbox::by(way, &p.root, facts(p))));
        }
    }

    #[test]
    fn commands_cant_reach_the_record_and_what_they_do_goes_back() {
        in_each(|start| {
            let p = Project::with_git();
            let capy = p.root.parent().unwrap().join("capy");
            let forge = format!(
                "for f in $(find {0} -type f); do echo forged >> $f; done; ls {0}/threads/*; echo x > {0}/new; \
             echo more >> a; echo b > b",
                capy.display()
            );
            let mut h = start(&p, &[reply(&[bash(&forge)]), says("Done.")]);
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
        });
    }

    /// Landlock lets a command change permissions and times of closed files. Then capy can lack something, but it puts
    /// nothing wrong back
    #[test]
    fn a_record_with_other_permissions_and_times() {
        in_each(|start| {
            let p = Project::with_git();
            let lines = [
                reply(&[bash("echo more >> a")]),
                says("Done."),
                reply(&[bash("echo again >> a; echo b > b; sh ./spoil")]),
                says("Done."),
            ];
            let mut h = start(&p, &lines);
            h.say("go");
            let git = p
                .store
                .home()
                .root()
                .join("threads")
                .join(p.id().to_string());
            let git = git.join("undo/git");
            assert!(git.join("index").exists());
            let mine = format!(
                "cd {0}; touch -d 2001-01-01T00:00:00 {0}/index; chmod 0 {0}/objects {0}/HEAD",
                git.display()
            );
            p.put("spoil", &mine);
            h.say("go on");
            let mode = |name: &str| fs::metadata(git.join(name)).unwrap().permissions().mode();
            let spoilt = mode("objects") & 0o777 == 0;
            eprintln!("a command could change permissions: {spoilt}");
            let preview = h.preview();
            if spoilt {
                let known = !files(&preview).is_empty();
                assert!(!known || preview.unrecorded.is_none(), "{preview:?}");
                assert!(!files(&preview).contains(&("spoil", How::Gone)));
            } else {
                assert_eq!(files(&preview), [("a", How::Back), ("b", How::Gone)]);
            }
            if !files(&preview).is_empty() {
                h.undo();
            }
            let now = p.text("a").unwrap();
            let right = ["a\nmore\n", "a\nmore\nagain\n"];
            assert!(right.contains(&&now[..]), "{now}");
            assert_eq!(p.text("spoil"), Some(mine));
            // So that the folder can be removed
            fs::set_permissions(git.join("objects"), PermissionsExt::from_mode(0o700)).unwrap();
        });
    }

    #[test]
    fn a_command_that_met_something_closed_confuses_nothing() {
        in_each(|start| {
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
            let mut h = start(&p, &lines);
            h.say("go");
            assert!(!closed.exists());
            let preview = h.preview();
            assert_eq!(files(&preview), [("a", How::Back)]);
            assert_eq!(stays(&preview), []);
            assert!(preview.ignored.is_empty() && preview.unrecorded.is_none());
            h.undo();
            assert_eq!(p.text("a").as_deref(), Some("a\n"));
        });
    }

    /// Of a folder that the user opened, only what the file tools did is known
    #[test]
    fn a_folder_opened_with_allow() {
        in_each(|start| {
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
            let mut h = start(&p, &lines);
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
        });
    }

    /// With bubblewrap the command isn't over before all that it started is, as bubblewrap itself holds the output open.
    /// With the others it goes on alone, and then its file isn't touched
    #[test]
    fn what_a_command_leaves_running() {
        in_each(|start| {
            let p = Project::with_git();
            p.put("log", "");
            let lines = [
                reply(&[bash(
                    "echo b > b; (for i in $(seq 40); do echo $i >> log; sleep 0.05; done) > /dev/null 2>&1 & \
                     until [ -s log ]; do sleep 0.01; done",
                )]),
                says("Done."),
            ];
            let mut h = start(&p, &lines);
            h.say("go");
            // Until it has written all, or writes no more as it was ended
            let mut last = p.text("log");
            let mut since = Instant::now();
            while last.as_ref().unwrap().lines().count() < 40
                && since.elapsed() < Duration::from_secs(3)
            {
                std::thread::sleep(Duration::from_millis(20));
                if last != p.text("log") {
                    last = p.text("log");
                    since = Instant::now();
                }
            }
            let preview = h.preview();
            assert!(files(&preview).contains(&("b", How::Gone)), "{preview:?}");
            let goes = files(&preview).contains(&("log", How::Back));
            let stay = stays(&preview).iter().any(|(name, _)| *name == "log");
            assert!(goes != stay, "{preview:?}");
            h.undo();
            let expected = if goes {
                Some(String::new())
            } else {
                last.clone()
            };
            assert_eq!((p.text("b"), p.text("log")), (None, expected));
            h.redo();
            assert_eq!((p.text("b").as_deref(), p.text("log")), (Some("b\n"), last));
        });
    }

    /// Landlock lets a command change what is in this folder, but make nothing directly in it. capy itself can
    #[test]
    fn a_folder_with_something_closed_in_it() {
        in_each(|start| {
            let mut p = Project::new();
            p.put("a", "a\n");
            p.put("sub/b", "b\n");
            p.put("gone", "mine\n");
            // Its record is in the project then
            p.store = ThreadStore::new(Home::new(p.root.join("capy")));
            p.put(".gitignore", "capy\n");
            p.git(&["init", "-q"]);
            let model_lines = [
                reply(&[bash(
                    "echo more >> a; echo more >> sub/b; echo c > sub/c; echo x > new; rm gone; ls capy; \
                     echo forged > capy/forged",
                )]),
                says("Done."),
            ];
            let mut h = start(&p, &model_lines);
            h.say("go");
            assert!(!p.path("capy/forged").exists());
            assert_eq!(p.text("a").as_deref(), Some("a\nmore\n"));
            let preview = h.preview();
            assert_eq!((stays(&preview), &preview.unrecorded), (vec![], &None));
            h.undo();
            let now = ["a", "sub/b", "gone", "sub/c", "new"].map(|name| p.text(name));
            let now = now.each_ref().map(Option::as_deref);
            assert_eq!(now, [Some("a\n"), Some("b\n"), Some("mine\n"), None, None]);
        });
    }

    /// Its text is nowhere else, so it stays. bubblewrap makes a disk of its own of each open folder, and `mv` then copies.
    /// So one that the same command also changes looks new there. Its text is in the record
    #[test]
    fn a_file_moved_here_from_a_folder_that_is_open() {
        in_each(|start| {
            let p = Project::new();
            p.put("a", "a\n");
            let other = p.root.parent().unwrap().join("other");
            fs::create_dir(&other).unwrap();
            fs::write(other.join("moved"), "mine\n").unwrap();
            fs::write(other.join("changed"), "mine\n").unwrap();
            // Older than the command, by more than some disks count
            std::thread::sleep(std::time::Duration::from_millis(2_500));
            let lines = [
                reply(&[bash(
                    "mv ../other/moved ../other/changed .; echo more >> changed",
                )]),
                says("Done."),
            ];
            let mut h = start(&p, &lines);
            let allow = Command::AccessAllow {
                what: other.display().to_string(),
                write: true,
                until: Until::Thread,
                sure: false,
            };
            h.client.blocking(allow).unwrap();
            h.say("go");
            let preview = h.preview();
            let looks_new = files(&preview) == [("changed", How::Gone)];
            assert!(looks_new || files(&preview).is_empty(), "{preview:?}");
            eprintln!("moved and changed, it looks new: {looks_new}");
            h.undo();
            assert_eq!(p.text("moved").as_deref(), Some("mine\n"));
            if looks_new {
                assert_eq!(p.text("changed"), None);
                h.redo();
            }
            assert_eq!(p.text("changed").as_deref(), Some("mine\nmore\n"));
        });
    }
}

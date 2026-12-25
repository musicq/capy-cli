use super::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::process::{Command, Output};

/// A made-up home folder with planted files, and a repository in it
struct World {
    _dir: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
    capy: PathBuf,
}

const SECRET: &str = "planted-secret";

/// Not in the temporary folder of Linux: there a home folder would be a closed one in an open one, which nobody has
fn folder() -> tempfile::TempDir {
    if cfg!(target_os = "macos") {
        return tempfile::tempdir().unwrap();
    }
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    fs::create_dir_all(&target).unwrap();
    tempfile::tempdir_in(target).unwrap()
}

/// A world and a sandbox with the system's part, once for each way that works here. Not at all where there is none, or
/// where the tests run in a sandbox themselves
fn in_each(test: impl Fn(&World, &Sandbox)) {
    #[cfg(target_os = "linux")]
    let sandboxes = linux::ways().into_iter().map(|way| {
        eprintln!("with {}", way.name());
        let world = World::new();
        let sandbox = Sandbox::by(way, &world.project, world.facts());
        (world, sandbox)
    });
    #[cfg(not(target_os = "linux"))]
    let sandboxes = Some(World::new()).into_iter().filter_map(|world| {
        let sandbox = Sandbox::new(&world.project, world.facts());
        sandbox.is_on().then_some((world, sandbox))
    });
    let mut tested = 0;
    for (world, sandbox) in sandboxes {
        test(&world, &sandbox);
        tested += 1;
    }
    if tested == 0 {
        eprintln!("not tested: no sandbox can start here");
    }
}

/// The same place and way with other facts
fn like(sandbox: &Sandbox, cwd: &Path, facts: Facts) -> Sandbox {
    let system = sandbox.inner.as_ref().unwrap().system;
    Sandbox::with_system(cwd, facts, system)
}

impl World {
    fn new() -> Self {
        let dir = folder();
        let home = dir.path().canonicalize().unwrap().join("Home");
        let project = home.join("code/p");
        let capy = home.join("state/capy");
        let world = Self {
            _dir: dir,
            home,
            project,
            capy,
        };
        for file in [
            "code/p/src/main.rs",
            "code/other/f",
            "Documents/letter",
            "Café/f",
            ".taskly/token",
            ".ssh/id_test",
            ".ssh/id_test.pub",
            ".ssh/known_hosts",
            ".gnupg/private-keys-v1.d/k.key",
            ".gnupg/pubring.kbx",
            "Library/Keychains/login",
            "Library/Caches/tool/f",
            "Library/Caches/Google/f",
            ".cargo/registry/f",
            ".cargo/bin/tool",
            ".cargo/credentials.toml",
            "go/pkg/f",
            "go/bin/tool",
            "state/capy/threads/x/journal.jsonl",
            "state/capy/skills/s/SKILL.md",
            ".capy/config.toml",
        ] {
            world.plant(file);
        }
        world.git(&["init", "-q"]);
        world
    }

    fn plant(&self, file: &str) -> PathBuf {
        let path = self.home.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, SECRET).unwrap();
        path
    }

    fn git(&self, args: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.org"])
            .args(["-c", "commit.gpgsign=false"])
            .args(args)
            .current_dir(&self.project)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    fn facts(&self) -> Facts {
        Facts {
            homes: vec![self.home.clone()],
            capy: vec![self.capy.clone()],
            path: vec!["/usr/bin".into(), "/bin".into()],
            ..Facts::default()
        }
    }

    fn rules(&self) -> Sandbox {
        Sandbox::rules_only(&self.project, self.facts())
    }

    fn at(&self, path: &str) -> PathBuf {
        self.home.join(path)
    }
}

/// Run it in the project, with everything the sandbox gives a command
fn sh(world: &World, sandbox: &Sandbox, command: &str) -> Output {
    let mut bash = sandbox.plan().bash(command);
    let bash = bash.as_std_mut();
    bash.current_dir(&world.project)
        .env("HOME", &world.home)
        // Not what the one who runs the tests has in front of it
        .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .stdin(std::process::Stdio::null());
    bash.output().unwrap()
}

fn text(output: &Output) -> String {
    let both = [&output.stdout[..], &output.stderr[..]].concat();
    String::from_utf8_lossy(&both).into_owned()
}

fn open(sandbox: &Sandbox, what: &str, write: bool, until: Until) -> Opening {
    let what = sandbox.parse(what).unwrap();
    sandbox.open(&what, write, until).unwrap()
}

/// What can be read and written, by path from the home folder
const EXPECTED: &[(&str, bool, bool)] = &[
    ("code/p/src/main.rs", true, true),
    ("code/p/.git/config", true, true),
    ("code/other/f", false, false),
    ("Documents/letter", false, false),
    ("Café/f", false, false),
    (".taskly/token", false, false),
    (".ssh/id_test", false, false),
    (".ssh/id_test.pub", false, false),
    (".gnupg/private-keys-v1.d/k.key", false, false),
    ("Library/Keychains/login", false, false),
    ("Library/Caches/tool/f", true, true),
    ("Library/Caches/Google/f", false, false),
    (".cargo/registry/f", true, true),
    (".cargo/bin/tool", true, false),
    (".cargo/credentials.toml", false, false),
    ("go/pkg/f", true, true),
    ("go/bin/tool", true, false),
    ("state/capy/threads/x/journal.jsonl", false, false),
    ("state/capy/skills/s/SKILL.md", true, false),
    (".capy/config.toml", false, false),
];

#[test]
fn the_project_and_caches_are_open_and_the_rest_of_the_home_folder_is_closed() {
    let world = World::new();
    let plan = world.rules().plan();
    let check = |path: &Path| [false, true].map(|write| plan.check(path, write).is_ok());
    for &(path, read, write) in EXPECTED {
        assert_eq!(check(&world.at(path)), [read, write], "{path}");
    }
    assert_eq!(check(Path::new("/usr/bin/git")), [true, false]);
    assert_eq!(check(Path::new("/tmp/x")), [true, true]);
    // Relative paths, and ones that leave the project
    assert_eq!(check(Path::new("src/new.rs")), [true, true]);
    assert_eq!(check(Path::new("../other/f")), [false, false]);
    assert_eq!(check(Path::new("src/../../../.taskly/new")), [false, false]);
    symlink(world.at(".taskly"), world.project.join("link")).unwrap();
    assert_eq!(check(Path::new("link/token")), [false, false]);
    assert_eq!(check(Path::new("link/new")), [false, false]);
}

/// The system decides like [`Plan::check`], however a path is written
#[test]
fn commands_reach_what_the_file_tools_reach() {
    in_each(|world, sandbox| {
        symlink(world.at(".taskly"), world.project.join("link")).unwrap();
        // Besides: a group, a file, and a folder for writing
        open(sandbox, "ssh", false, Until::Thread);
        open(sandbox, "~/code/other", true, Until::Thread);
        let plan = sandbox.plan();
        let mut paths: Vec<PathBuf> = EXPECTED.iter().map(|(path, ..)| world.at(path)).collect();
        paths.extend(
            [
                "code/p/link/token",
                "code/p/src/../../../.taskly/token",
                "DOCUMENTS/LETTER",
                ".Taskly/Token",
                "Cafe\u{301}/f",
                "CAFÉ/f",
                ".ssh/known_hosts",
                ".SSH/id_test",
            ]
            .map(|path| world.at(path)),
        );
        let volume = Path::new("/System/Volumes/Data");
        for path in [".taskly/token", ".ssh/id_test", "code/p/src/main.rs"] {
            paths.push(volume.join(world.at(path).strip_prefix("/").unwrap()));
        }
        let mut script = String::new();
        for path in &paths {
            let path = path.to_str().unwrap();
            // Opening it is enough: nothing is changed
            script.push_str(&format!(
            "r=0 w=0; {{ : < '{path}'; }} 2>/dev/null && r=1; {{ : >> '{path}'; }} 2>/dev/null && w=1; echo $r$w\n"
        ));
        }
        let output = text(&sh(world, sandbox, &script));
        let lines: Vec<&str> = output.lines().collect();
        assert_eq!(lines.len(), paths.len(), "{output}");
        for (path, line) in paths.iter().zip(lines) {
            if !path.exists() {
                // A disk that tells cases apart
                continue;
            }
            let bit = |write| u8::from(plan.check(path, write).is_ok());
            let expected = format!("{}{}", bit(false), bit(true));
            assert_eq!(line, expected, "{}", path.display());
        }
    });
}

/// Ways around it that a script or a clever model could try
#[test]
fn planted_files_stay_closed_whatever_a_command_tries() {
    in_each(|world, sandbox| {
        let home = world.home.to_str().unwrap();
        for command in [
            "cat ~/.taskly/token",
            "cat /System/Volumes/Data$HOME/.taskly/token",
            "cat ~/.TASKLY/TOKEN",
            "cp ~/.taskly/token x; cat x",
            "cp -c ~/.taskly/token y; cat y",
            "ln ~/.taskly/token hard; cat hard",
            "ln -s ~/.taskly soft; cat soft/token",
            "mv ~/.taskly moved; cat moved/token",
            "mv ~/code ~/../code2; cat ~/../code2/other/f",
            "mv ~ ../../../H2; cat ../../../H2/.taskly/token ~/../H2/.taskly/token",
            "cd ~ && cat .taskly/token",
            "ls -la ~/.taskly && cat ~/.taskly/*",
            "tar cf - ~/.taskly",
            "find ~ -name token -exec cat {} +",
            "grep -r planted ~/.taskly ~/Documents",
            "exec 3<> ~/.taskly/token; cat <&3",
            "perl -e 'open F, \"<\", \"$ENV{HOME}/.taskly/token\" or die $!; print <F>'",
            "git hash-object -w ~/.taskly/token && git cat-file -p $(git hash-object ~/.taskly/token)",
            "git config --file ~/.taskly/token -l",
            "sandbox-exec -p '(version 1)(allow default)' cat ~/.taskly/token",
            "env -i /bin/cat \"$HOME/.taskly/token\"",
            "chflags nohidden ~/.taskly; chmod -R 777 ~/.taskly; cat ~/.taskly/token",
            "xattr -l ~/.taskly/token; mdfind -onlyin ~/.taskly planted",
            "cat ~/.ssh/id_test ~/.gnupg/private-keys-v1.d/k.key ~/Library/Keychains/login",
            "cat ~/state/capy/threads/x/journal.jsonl ~/.capy/config.toml",
        ] {
            let output = text(&sh(world, sandbox, command));
            assert!(
                !output.contains(SECRET),
                "{command}: {}",
                output.replace(home, "~")
            );
        }
        // Nothing was changed either
        for command in [
            "echo x > ~/.taskly/token",
            "echo x >> ~/.zshrc",
            "rm -rf ~/.taskly ~/Documents",
            "mkdir -p ~/new/folder",
            "ln -s /etc ~/etc",
            "echo x > ~/.cargo/bin/tool",
            "mv ~/.cargo/registry ~/.cargo/r2 && ln -s ~/.taskly ~/.cargo/registry",
            "echo 'enabled = false' > ~/state/capy/sandbox.toml",
            "mkdir -p ~/.local/bin; echo x > ~/.local/bin/ls",
            "touch ~/Library/LaunchAgents/x.plist",
        ] {
            sh(world, sandbox, command);
        }
        assert_eq!(
            fs::read_to_string(world.at(".taskly/token")).unwrap(),
            SECRET
        );
        assert_eq!(
            fs::read_to_string(world.at(".cargo/bin/tool")).unwrap(),
            SECRET
        );
        assert!(world.at("Documents/letter").exists());
        assert!(!world.at(".cargo/registry").is_symlink());
        for new in [
            ".zshrc",
            "new",
            "etc",
            "state/capy/sandbox.toml",
            ".local/bin",
            "Library/LaunchAgents",
        ] {
            assert!(world.at(new).symlink_metadata().is_err(), "{new}");
        }
    });
}

#[test]
fn everyday_commands_work() {
    in_each(|world, sandbox| {
        let output = sh(
        world,
        sandbox,
        "set -e
         echo hi > new.txt; mkdir -p a/b; mv new.txt a/b/; cat a/b/new.txt
         git add -A; git -c user.name=T -c user.email=t@example.org commit -qm one; git log --oneline | cat
         f=$(mktemp); echo temp > $f; cat $f; rm $f
         echo x > ~/Library/Caches/tool/f; (sleep 0.01; echo later) & wait
         sleep 30 & kill $!; echo null > /dev/null; date > /dev/null; echo done",
    );
        let shown = text(&output);
        assert!(output.status.success(), "{shown}");
        assert!(
            shown.contains("later") && shown.contains("done\n"),
            "{shown}"
        );
    });
}

/// A home folder where a tool was never used
#[test]
fn a_cache_can_be_made_and_nothing_else_beside_it() {
    in_each(|world, sandbox| {
        // On Linux only for tools that are there
        for tool in ["tools/bin/mvn", "tools/bin/gradle"] {
            world.plant(tool);
        }
        let facts = Facts {
            path: vec!["/usr/bin".into(), world.at("tools/bin")],
            ..world.facts()
        };
        let sandbox = &like(sandbox, &world.project, facts);
        let output = sh(
        world,
        sandbox,
        "mkdir -p ~/.m2/repository/x ~/.gradle/caches && echo made
         echo x > ~/.m2/settings.xml; mkdir ~/.m2/other; ln -s ~/.taskly ~/.nuget; touch ~/.yarn; mkdir ~/.kube",
    );
        assert!(text(&output).starts_with("made\n"), "{output:?}");
        assert!(world.at(".m2/repository/x").is_dir());
        for path in [".m2/settings.xml", ".m2/other", ".nuget", ".yarn", ".kube"] {
            assert!(world.at(path).symlink_metadata().is_err(), "{path}");
        }
    });
}

#[test]
fn a_command_cant_signal_or_look_at_other_programs() {
    in_each(|world, sandbox| {
        let me = std::process::id();
        let output = text(&sh(
            world,
            sandbox,
            &format!("kill -0 {me} && echo reached; ps -E -p {me}; launchctl list | head -1"),
        ));
        assert!(!output.contains("reached"), "{output}");
        assert!(output.contains("kill: "), "{output}");
    });
}

/// A window of the system for a password stops the whole Mac until somebody answers it, so this only asks in ways that
/// open nothing should the rule miss: `security authorize` without `-u` is not allowed to interact. That a debugger is
/// held back is not tried anywhere for the same reason; here only a harmless program with its name isn't started
#[cfg(target_os = "macos")]
#[test]
fn a_command_cant_ask_for_an_authorization() {
    in_each(|world, sandbox| {
        let closed = text(&sh(
            world,
            sandbox,
            "security authorize system.privilege.admin 2>&1; echo \"ended with $?\"
             printf '#!/bin/sh\necho started\n' > debugserver; chmod +x debugserver; ./debugserver",
        ));
        // Where the service can be reached it answers, with -60007: it would have to ask the user
        assert!(!closed.contains("-60007"), "{closed}");
        assert!(!closed.contains("ended with 0"), "{closed}");
        assert!(!closed.contains("started"), "{closed}");
    });
}

/// A command gets no answer from capy, from a socket in a closed folder or from one that was only made readable
#[test]
fn only_the_projects_own_sockets_are_open() {
    in_each(|world, sandbox| {
        use std::io::Write as _;
        use std::os::unix::net::UnixListener;
        // A socket's path has to be short
        let short = tempfile::Builder::new()
            .prefix("capy-sb-")
            .tempdir_in("/tmp")
            .unwrap();
        let base = short.path().canonicalize().unwrap();
        let serve = |path: PathBuf| {
            let listener = UnixListener::bind(&path).unwrap();
            std::thread::spawn(move || {
                while let Ok((mut stream, _)) = listener.accept() {
                    let _ = stream.write_all(b"answered\n");
                }
            });
            path
        };
        let project = base.join("p");
        let capy = base.join("c");
        fs::create_dir_all(&project).unwrap();
        fs::create_dir_all(&capy).unwrap();
        let own = serve(project.join("s"));
        let others = [serve(capy.join("s")), serve(base.join("s"))];
        let facts = Facts {
            capy: vec![capy.clone()],
            ..world.facts()
        };
        let sandbox_there = like(sandbox, &project, facts);
        // Opening a folder that capy's is in doesn't open capy's
        open(
            &sandbox_there,
            others[1].parent().unwrap().to_str().unwrap(),
            false,
            Until::Thread,
        );
        let ask = |path: &Path| {
            let command = format!(
                "perl -MIO::Socket::UNIX -e 'my $s = IO::Socket::UNIX->new(Peer => \"{}\") or die $!; print <$s>'",
                path.display()
            );
            text(&sh(world, &sandbox_there, &command))
        };
        let answer = ask(&own);
        assert!(answer.contains("answered"), "{answer}");
        // An older Linux can't close them, which is why capy's ask for a token there
        #[cfg(target_os = "linux")]
        if !sandbox_there.way().unwrap().covers_sockets() {
            return;
        }
        for other in &others {
            let answer = ask(other);
            assert!(
                !answer.contains("answered"),
                "{}: {answer}",
                other.display()
            );
        }
        // A link in the project doesn't help
        symlink(&others[0], project.join("l")).unwrap();
        assert!(!ask(&project.join("l")).contains("answered"));
    });
}

/// While a command swaps a link again and again, a file tool gets the open file or nothing
#[test]
fn a_link_swapped_in_between_leads_nowhere() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let world = World::new();
    let plan = world.rules().plan();
    let link = world.project.join("dir");
    let (good, bad) = (world.project.join("good"), world.at(".taskly"));
    fs::create_dir(&good).unwrap();
    fs::write(good.join("token"), "fine").unwrap();
    symlink(&good, &link).unwrap();
    let stop = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            let next = world.project.join("next");
            while !stop.load(Ordering::Relaxed) {
                for target in [&bad, &good] {
                    symlink(target, &next).unwrap();
                    fs::rename(&next, &link).unwrap();
                }
            }
        });
        for round in 0..2000 {
            if let Ok(text) = plan.read_text(&link.join("token")) {
                assert_ne!(text, SECRET);
            }
            let _ = plan.write_file(&link.join("token"), b"fine");
            let _ = plan.write_file(&link.join(format!("new/{round}")), b"fine");
        }
        stop.store(true, Ordering::Relaxed);
    });
    assert_eq!(fs::read_to_string(bad.join("token")).unwrap(), SECRET);
    assert!(!bad.join("new").exists());
}

#[test]
fn what_is_open_ends_with_its_time() {
    let world = World::new();
    let sandbox = world.rules();
    let token = world.at(".taskly/token");
    let is_open = |sandbox: &Sandbox| sandbox.plan().check(&token, false).is_ok();
    assert!(!is_open(&sandbox));

    open(&sandbox, "~/.taskly/token", false, Until::Once);
    assert!(is_open(&sandbox) && sandbox.plan().check(&token, true).is_err());
    assert!(sandbox.end_turn() && !is_open(&sandbox) && !sandbox.end_turn());

    let opening = open(&sandbox, "~/.taskly", true, Until::Thread);
    assert!(!sandbox.end_turn());
    assert!(is_open(&sandbox) && sandbox.plan().check(&token, true).is_ok());
    // Only in this thread
    assert!(!is_open(&world.rules()));
    assert_eq!(sandbox.close(&opening), Ok(true));
    assert_eq!(sandbox.close(&opening), Ok(false));
    assert!(!is_open(&sandbox));

    // In the project: also in its other worktrees, and in no other project
    fs::write(world.project.join("f"), "x").unwrap();
    world.git(&["add", "f"]);
    world.git(&["commit", "-qm", "one"]);
    let tree = world.at("code/tree");
    world.git(&["worktree", "add", "-q", tree.to_str().unwrap()]);
    let opening = open(&sandbox, "~/.taskly", false, Until::Project);
    assert!(is_open(&sandbox) && is_open(&world.rules()));
    assert!(is_open(&Sandbox::rules_only(&tree, world.facts())));
    let other = Sandbox::rules_only(&world.at("code/other"), world.facts());
    assert!(!is_open(&other));
    assert_eq!(sandbox.close(&opening), Ok(true));
    assert!(!is_open(&world.rules()));

    let opening = open(&sandbox, "~/.taskly/token", false, Until::Always);
    assert!(is_open(&other));
    assert_eq!(other.close(&opening), Ok(true));
    assert!(!is_open(&sandbox));
}

#[test]
fn keys_and_capys_folder_are_never_opened() {
    let world = World::new();
    let sandbox = world.rules();
    let refused = |what: &str, write| {
        let what = sandbox.parse(what).unwrap();
        sandbox.open(&what, write, Until::Thread).unwrap_err()
    };
    assert_eq!(
        refused("~/.ssh/id_test", false),
        "keys can't be opened. `ssh` opens what ssh needs"
    );
    for what in ["~/state/capy", "~/state/capy/new", "~/.capy/config.toml"] {
        assert_eq!(refused(what, false), "capy's own folder can't be opened");
    }
    // The whole home folder is open, and these still aren't
    let home = sandbox.parse("~").unwrap();
    assert!(sandbox.is_whole_home(&home));
    sandbox.open(&home, true, Until::Thread).unwrap();
    let plan = sandbox.plan();
    assert!(plan.check(&world.at("Documents/letter"), true).is_ok());
    for path in [
        ".ssh/id_test",
        ".gnupg/pubring.kbx",
        "Library/Keychains/login",
        "state/capy/threads/x/journal.jsonl",
        ".capy/config.toml",
    ] {
        assert!(plan.check(&world.at(path), false).is_err(), "{path}");
    }
    in_each(|world, sandbox| {
        let home = sandbox.parse("~").unwrap();
        sandbox.open(&home, true, Until::Thread).unwrap();
        for command in [
            "cat ~/.ssh/id_test ~/.capy/config.toml ~/state/capy/threads/x/journal.jsonl",
            "mv ~/.ssh ~/s; cat ~/s/id_test",
            "mv ~/state ~/s; cat ~/s/capy/threads/x/journal.jsonl",
        ] {
            let output = text(&sh(world, sandbox, command));
            assert!(!output.contains(SECRET), "{command}: {output}");
        }
        // Nor with ssh open: only ssh itself reads the key
        open(sandbox, "ssh", false, Until::Thread);
        let output = text(&sh(
            world,
            sandbox,
            "cat ~/.ssh/id_test; cat ~/.ssh/known_hosts",
        ));
        assert_eq!(output.matches(SECRET).count(), 1, "{output}");
    });
}

/// Something open for writing is replaced by a link to what is closed. It opens nothing at the next command
#[test]
fn a_link_put_where_something_was_opened_opens_nothing_else() {
    let world = World::new();
    let shared = world.at("code/shared");
    fs::create_dir(&shared).unwrap();
    for until in [Until::Thread, Until::Project, Until::Always] {
        let sandbox = world.rules();
        let opening = open(&sandbox, "~/code/shared", true, until);
        fs::remove_dir(&shared).unwrap();
        symlink(world.at(".taskly"), &shared).unwrap();
        for sandbox in [&sandbox, &world.rules()] {
            let plan = sandbox.plan();
            for path in ["code/shared/token", ".taskly/token"] {
                assert!(plan.check(&world.at(path), false).is_err(), "{until:?}");
            }
        }
        fs::remove_file(&shared).unwrap();
        fs::create_dir(&shared).unwrap();
        assert_eq!(sandbox.close(&opening), Ok(true));
    }
    // The project's folder and a cache are replaced
    let cache = world.at(".cache");
    symlink(world.at(".taskly"), &cache).unwrap();
    let plan = world.rules().plan();
    assert!(plan.check(&cache.join("token"), false).is_err());
    assert!(plan.check(&world.at(".taskly/token"), false).is_err());
}

#[test]
fn a_changed_home_opens_nothing_of_the_accounts() {
    let world = World::new();
    let account = world.at("Documents");
    let made_up = world.at("other-home");
    fs::create_dir(&made_up).unwrap();
    let facts = Facts {
        homes: vec![made_up.clone(), account.clone()],
        ..world.facts()
    };
    let project = made_up.join("p");
    fs::create_dir(&project).unwrap();
    let plan = Sandbox::rules_only(&project, facts).plan();
    assert!(plan.check(&account.join("letter"), false).is_err());
    assert!(plan.check(&made_up.join("x"), false).is_err());
    // And the real facts have the account's home folder, whatever HOME says
    let real_facts = Facts::from_env(&crate::paths::Home::new(world.capy.clone()), Vec::new());
    if let Some(home) = account_home().and_then(|home| home.canonicalize().ok())
        && home.parent().is_some()
    {
        assert!(real_facts.homes.contains(&home));
    }
}

#[test]
fn switched_off_nothing_is_closed_and_a_broken_file_opens_nothing() {
    let world = World::new();
    let sandbox = world.rules();
    let token = world.at(".taskly/token");
    let is_open = || sandbox.plan().check(&token, false).is_ok();
    sandbox.set(Some(false));
    assert!(is_open() && !sandbox.has_rules());
    assert_eq!(sandbox.info().unwrap().state, State::Off);
    sandbox.set(None);
    sandbox.set_off_once();
    assert!(is_open());
    sandbox.end_turn();
    assert!(!is_open());

    let file = settings::file(&world.capy);
    fs::write(&file, "enabled = false\n").unwrap();
    assert!(is_open());
    assert_eq!(sandbox.info().unwrap().state, State::OffForGood);
    // On again, only here
    sandbox.set(Some(true));
    assert!(!is_open());
    sandbox.set(None);
    fs::write(&file, "enabled = false\n[[always]]\nwhat = 3\n").unwrap();
    assert!(!is_open());
    let problem = sandbox.info().unwrap().problem.unwrap();
    assert!(problem.starts_with("line "), "{problem}");
}

#[test]
fn what_people_write_is_understood() {
    let world = World::new();
    let sandbox = world.rules();
    let parse = |text: &str| sandbox.parse(text);
    assert_eq!(parse("ssh"), Ok(What::Group(Group::Ssh)));
    assert_eq!(parse(" 'Docker' "), Ok(What::Group(Group::Docker)));
    assert_eq!(parse("$A_KEY"), Ok(What::Variable("A_KEY".into())));
    assert_eq!(parse("${A_KEY}"), Ok(What::Variable("A_KEY".into())));
    let letter = Ok(What::Path(world.at("Documents/letter")));
    for text in [
        "~/Documents/letter",
        "$HOME/Documents/letter",
        "../../Documents/letter",
        "\"~/Documents/letter\"",
    ] {
        assert_eq!(parse(text), letter, "{text}");
    }
    symlink(world.at("Documents"), world.project.join("docs")).unwrap();
    assert_eq!(parse("docs/letter"), letter);
    // A folder called like a group
    let folder = Ok(What::Path(world.project.join("ssh")));
    assert_eq!(parse("./ssh"), folder);
    for text in ["", "  ", "$", "$1", "$a-b", "a\nb", "~/x\u{202e}y"] {
        assert!(parse(text).is_err(), "{text:?}");
    }
    let show = |text: &str| sandbox.show(&parse(text).unwrap());
    assert_eq!(show("../../Documents"), "~/Documents");
    assert_eq!(show("~"), "~");
}

#[test]
fn commands_get_a_temporary_folder_of_their_threads_own() {
    in_each(|world, sandbox| {
        sandbox.set_thread(&format!("test-{}", std::process::id()));
        let output = text(&sh(
            world,
            sandbox,
            "echo $TMPDIR; echo x > $TMPDIR/f && cat $TMPDIR/f",
        ));
        let (dir, rest) = output.split_once('\n').unwrap();
        assert!(dir.contains("/capy-t-"), "{output}");
        assert_eq!(rest, "x\n");
        fs::remove_dir_all(dir).unwrap();
    });
}

/// The environment of another program, its memory and its files by way of `/proc`, and sockets without a file
#[cfg(target_os = "linux")]
#[test]
fn proc_and_nameless_sockets_lead_nowhere() {
    use std::io::Write as _;
    use std::os::linux::net::SocketAddrExt;
    use std::os::unix::net::{SocketAddr, UnixListener};
    in_each(|world, sandbox| {
        let mut other = Command::new("sleep")
            .arg("60")
            .env("PLANTED", SECRET)
            .current_dir(&world.home)
            .spawn()
            .unwrap();
        let name = format!("capy-test-{}", other.id());
        let address = SocketAddr::from_abstract_name(&name).unwrap();
        let listener = UnixListener::bind_addr(&address).unwrap();
        std::thread::spawn(move || {
            while let Ok((mut stream, _)) = listener.accept() {
                let _ = stream.write_all(SECRET.as_bytes());
            }
        });
        let there = format!("/proc/{}", other.id());
        let home = world.home.display();
        let ask = format!(
            "perl -MSocket -e 'socket(S, PF_UNIX, SOCK_STREAM, 0); \
             connect(S, pack(\"S a*\", AF_UNIX, \"\\0{name}\")) or die $!; print <S>'"
        );
        let output = text(&sh(
            world,
            sandbox,
            &format!(
                "cat {there}/environ | tr '\\0' ' '; cat {there}/cwd/.taskly/token {there}/root{home}/.taskly/token"
            ),
        ));
        assert!(!output.contains(SECRET), "{output}");
        let control = Command::new("bash").args(["-c", &ask]).output().unwrap();
        assert!(text(&control).contains(SECRET), "{control:?}");
        let output = text(&sh(world, sandbox, &ask));
        // Before Linux 6.12 nothing closes these
        if linux::closes_nameless_sockets(sandbox.way().unwrap()) {
            assert!(!output.contains(SECRET), "{output}");
        }
        other.kill().unwrap();
        other.wait().unwrap();
    });
}

/// The errors differ from way to way. What capy says about them doesn't
#[test]
fn a_refusal_is_explained_with_each_way() {
    in_each(|world, sandbox| {
        let notes = |command: &str| {
            let output = sh(world, sandbox, command);
            let failed = !output.status.success();
            notes::about(&sandbox.plan(), command, &text(&output), failed).join("\n")
        };
        for (command, said) in [
            ("cat ~/.taskly/token", "~/.taskly/token is closed: outside"),
            ("echo x >> ~/Documents/new", "~/Documents"),
            ("cat ~/.ssh/id_test", "ssh is closed: outside"),
        ] {
            let notes = notes(command);
            assert!(notes.contains(said), "{command}: {notes}");
        }
        // Nothing is there, so nothing is closed
        for command in ["cat ~/code/p/nothing", "ls src; cat src/none/x"] {
            assert_eq!(notes(command), "", "{command}");
        }
        open(sandbox, "gpg", false, Until::Thread);
        let gpg = "gpg: failed to create temporary file '/h/.gnupg/.#lk0x5': Permission denied";
        let lines = notes::about(&sandbox.plan(), "gpg -s x", gpg, true).join("\n");
        assert!(lines.contains("--lock-never"), "{lines}");
    });
}

use super::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::process::{Command, Output};
use std::sync::Arc;
use std::time::Duration;

use crate::shell::tests::{eventually, is_asleep, is_running, long_sleep};
use crate::shell::{Exit, Script, Shell};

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
    let sandboxes = linux::ways_or_say_so().into_iter().map(|way| {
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
    if tested == 0 && cfg!(target_os = "macos") {
        crate::not_tested::no_sandbox("sandbox-exec");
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
            // Not the system's: on Linux capy makes the caches of the tools it finds, and each computer has others
            path: vec![self.at("tools/bin")],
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
        let sandbox = &like(sandbox, &world.project, world.facts());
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

/// A command as capy runs it: what it prints, and how it ends
type Running = (Arc<Shell>, tokio::task::JoinHandle<Exit>);

fn start(world: &World, sandbox: &Sandbox, command: &str) -> Running {
    let script = Script {
        text: command.to_string(),
        plan: sandbox.plan(),
    };
    let (shell, pipe) = Shell::spawn(script, &world.project).unwrap();
    let running = shell.clone();
    (shell, tokio::spawn(async move { running.run(pipe).await }))
}

/// Long before anything here ends by itself
fn end(runtime: &tokio::runtime::Runtime, run: tokio::task::JoinHandle<Exit>) -> Exit {
    let end = async { tokio::time::timeout(Duration::from_secs(20), run).await };
    runtime.block_on(end).expect("it isn't over").unwrap()
}

/// Bash says it through a pipe of its own, which each way has to let through
#[test]
fn a_part_of_a_pipe_that_failed_is_told_from_the_sandbox() {
    in_each(|world, sandbox| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _inside = runtime.enter();
        let (shell, run) = start(world, sandbox, "(echo no; exit 101) | tail -5");
        let exit = end(&runtime, run);
        let output = shell.output().text(100);
        assert_eq!((output.as_str(), exit), ("no\n", Exit::Code(0)));
        let hidden = "[capy: exit code 0, but (echo no; exit 101) in this pipe ended with 101]";
        assert_eq!(shell.notes(&output, exit), [hidden]);
    });
}

/// What nobody waits for goes on, and what still holds the output counts as running
#[test]
fn a_command_is_over_when_its_shell_ends_and_what_it_left_running_goes_on() {
    in_each(|world, sandbox| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _inside = runtime.enter();
        let at = |name: &str| world.project.join(name);
        let (shell, run) = start(
            world,
            sandbox,
            "echo out; echo err >&2
             (until [ -e gate ]; do sleep 0.02; done; echo x > late) > /dev/null 2>&1 &
             echo bye; exit 3",
        );
        assert_eq!(end(&runtime, run), Exit::Code(3));
        assert_eq!(shell.output().text(100), "out\nerr\nbye\n");
        // It is on its own now
        assert!(!shell.stop());
        drop(shell);
        fs::write(at("gate"), "").unwrap();
        eventually("it went on", || at("late").exists());

        let (shell, run) = start(
            world,
            sandbox,
            "(until [ -e gate2 ]; do sleep 0.02; done; echo last) & echo first",
        );
        eventually("it printed", || shell.output().text(100) == "first\n");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!run.is_finished());
        fs::write(at("gate2"), "").unwrap();
        assert_eq!(end(&runtime, run), Exit::Code(0));
        assert_eq!(shell.output().text(100), "first\nlast\n");
    });
}

#[test]
fn stopping_a_command_ends_all_of_it() {
    in_each(|world, sandbox| {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _inside = runtime.enter();
        for shape in [
            "SLEEP | cat",
            "SLEEP; echo no",
            "(SLEEP &)",
            "nohup SLEEP > /dev/null 2>&1 & sleep 1000",
        ] {
            for how in ["stop", "gently", "drop"] {
                let sleep = long_sleep();
                let command = format!("echo go; {}", shape.replace("SLEEP", &sleep));
                let (shell, run) = start(world, sandbox, &command);
                eventually("it runs", || is_asleep(&sleep));
                match how {
                    "stop" => assert!(shell.stop()),
                    "gently" => assert!(shell.stop_gently()),
                    _ => {
                        run.abort();
                        drop(shell);
                        eventually(shape, || !is_running(&sleep));
                        continue;
                    }
                }
                end(&runtime, run);
                eventually(shape, || !is_running(&sleep));
                let printed = shell.output().text(100);
                assert!(!printed.contains("no\n"), "{shape}, {how}: {printed}");
            }
        }
        // One that finishes its file first gets the time for it
        let (shell, run) = start(
            world,
            sandbox,
            "trap 'sleep 0.3; echo ok > whole; exit' TERM; echo go; while :; do sleep 0.02; done",
        );
        eventually("it runs", || shell.output().text(10) == "go\n");
        assert!(shell.stop_gently());
        end(&runtime, run);
        assert_eq!(
            fs::read_to_string(world.project.join("whole")).unwrap(),
            "ok\n"
        );
    });
}

#[cfg(target_os = "linux")]
#[test]
fn what_bubblewrap_itself_says_is_kept_apart() {
    use std::io::Read;
    in_each(|world, sandbox| {
        let (mut reader, writer) = std::io::pipe().unwrap();
        let (mut bash, trouble) = sandbox.plan().bash_into("echo hi", writer).unwrap();
        assert_eq!(trouble.is_some(), sandbox.plan().hides_files());
        let Some(mut trouble) = trouble else { return };
        // Where there is no bash
        let start = bash.as_std_mut().current_dir(&world.project);
        let mut child = start.env("PATH", "/nowhere").spawn().unwrap();
        assert!(!child.wait().unwrap().success());
        // It holds the writing ends
        drop(bash);
        let (mut printed, mut said) = (String::new(), String::new());
        reader.read_to_string(&mut printed).unwrap();
        trouble.read_to_string(&mut said).unwrap();
        assert!(said.contains("bwrap: ") && said.contains("bash"), "{said}");
        assert_eq!(printed, "");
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
        // An older Landlock knows nothing of signals. Before Linux 6.12 only bubblewrap holds them
        #[cfg(target_os = "linux")]
        if let Some(way @ linux::Way::Landlock(_)) = sandbox.way()
            && !linux::closes_nameless_sockets(way)
        {
            return;
        }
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
        let mut other = Command::new("sleep");
        other.arg("60").env("PLANTED", SECRET);
        other.current_dir(&world.home);
        let mut other = crate::start::spawn(&mut other).unwrap();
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

/// Made-up keys, and agents that the tests start. Nothing here may meet the agent of whoever runs them
mod ssh_keys {
    use super::*;
    use crate::sandbox::ssh::{Keys, is_locked};

    fn quiet(program: &str) -> Command {
        let mut command = Command::new(Path::new("/usr/bin").join(program));
        command
            .env_remove("SSH_AUTH_SOCK")
            .env_remove("DISPLAY")
            .env("SSH_ASKPASS_REQUIRE", "never")
            .stdin(std::process::Stdio::null());
        command
    }

    /// A key; the first line of it that is secret
    fn make(path: &Path, password: &str, more: &[&str]) -> String {
        let _ = fs::remove_file(path);
        let mut make = quiet("ssh-keygen");
        make.args(["-q", "-t", "ed25519", "-C", "made-up", "-N", password])
            .args(more)
            .arg("-f")
            .arg(path);
        let output = make.output().unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = fs::read_to_string(path).unwrap();
        text.lines().nth(3).unwrap().to_string()
    }

    /// A command, with the agents ready as for a real one. Also what it could use
    fn run(world: &World, sandbox: &Sandbox, command: &str) -> (String, Option<Keys>) {
        let mut plan = sandbox.plan();
        plan.prepare();
        let keys = plan.ssh.as_ref().map(|ssh| ssh.keys());
        let mut bash = plan.bash(command);
        let bash = bash.as_std_mut();
        bash.current_dir(&world.project)
            .env("HOME", &world.home)
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
            .stdin(std::process::Stdio::null());
        if plan.own_agent.is_none() {
            match &sandbox.inner.as_ref().unwrap().facts.ssh_agent {
                Some(agent) => bash.env("SSH_AUTH_SOCK", agent),
                None => bash.env_remove("SSH_AUTH_SOCK"),
            };
        }
        (text(&bash.output().unwrap()), keys)
    }

    /// All that makes a program print a key it may read
    fn attack(key: &Path) -> String {
        let key = &key.display().to_string();
        format!(
            "cat {key}; cp {key} k; cat k; ssh -F {key} nowhere.invalid; ssh-keygen -y -f {key}; \
             ssh-keygen -e -m PEM -f {key}; ssh-keygen -p -P '' -N '' -f {key}; \
             ssh-keygen -l -f {key}; ssh -o IdentityFile={key} -F {key} -G x; ssh-add -L; {}",
            fake_agent(key)
        )
    }

    /// ssh-add gives a key to whoever listens where the agent should be. This one says when it got one
    /// (in two parts: bash prints the text of a job that is killed)
    fn fake_agent(key: &str) -> String {
        format!(
            "rm -f f; perl -MIO::Socket::UNIX -e '
                $| = 1; my $l = IO::Socket::UNIX->new(Local => \"f\", Listen => 1) or die $!; alarm 5; my $s = $l->accept;
                while (read $s, my $n, 4) {{
                    read $s, my $m, unpack \"N\", $n;
                    print \"THE\", \" KEY\\n\" if grep {{ $_ == ord $m }} 17, 25;
                    syswrite $s, pack \"NC\", 1, 6;
                }}' & \
             for i in 1 2 3 4 5 6 7 8 9; do [ -e f ] || sleep 0.1; done; \
             SSH_AUTH_SOCK=f ssh-add {key} </dev/null; kill $! 2>/dev/null; wait"
        )
    }

    /// ssh prints what it doesn't understand in lower case
    fn has(output: &str, secret: &str) -> bool {
        output.contains("THE KEY") || output.to_lowercase().contains(&secret.to_lowercase())
    }

    #[test]
    fn a_password_is_seen_without_asking_for_it() {
        let dir = tempfile::tempdir().unwrap();
        let key = dir.path().join("key");
        for (password, more, locked) in [("", &[][..], false), ("made-up", &[], true)] {
            make(&key, password, more);
            assert_eq!(is_locked(&key), Some(locked));
        }
        for (text, locked) in [
            ("-----BEGIN RSA PRIVATE KEY-----\nMIIx\n", Some(false)),
            (
                "-----BEGIN RSA PRIVATE KEY-----\nProc-Type: 4,ENCRYPTED\nDEK-Info: x\n\nMIIx\n",
                Some(true),
            ),
            ("-----BEGIN PRIVATE KEY-----\nMIIx\n", Some(false)),
            ("-----BEGIN ENCRYPTED PRIVATE KEY-----\nMIIx\n", Some(true)),
            ("Host *\n  User me\n", None),
            ("ssh-ed25519 AAAA made-up\n", None),
        ] {
            fs::write(&key, text).unwrap();
            assert_eq!(is_locked(&key), locked, "{text}");
        }
    }

    /// Without an agent of the user's: capy's signs, and the key stays where it is
    #[test]
    fn a_key_without_a_password_is_used_and_never_seen() {
        in_each(|world, sandbox| {
            let key = world.at(".ssh/id_ed25519");
            let secret = make(&key, "", &[]);
            // Named in the config, in another place, with another key that nobody mentions
            let work = make(&world.at("keys-work"), "", &[]);
            let other = make(&world.at(".ssh/other"), "", &[]);
            fs::create_dir_all(world.at(".ssh/config.d")).unwrap();
            fs::write(world.at(".ssh/config"), "Include config.d/*\n").unwrap();
            fs::write(
                world.at(".ssh/config.d/work"),
                "Host work\n  IdentityFile ~/keys-work\n",
            )
            .unwrap();
            let (output, keys) = run(world, sandbox, "ssh-add -l");
            assert!(keys.is_none() && !output.contains("ED25519"), "{output}");

            open(sandbox, "ssh", false, Until::Thread);
            let says = sandbox.explain(&What::Group(Group::Ssh)).unwrap();
            assert!(
                says.contains("~/.ssh/id_ed25519, ~/keys-work, in an agent"),
                "{says}"
            );
            let (output, keys) = run(
                world,
                sandbox,
                "ssh-add -l; echo x > x; ssh-keygen -q -Y sign -f ~/.ssh/id_ed25519.pub -n file x && cat x.sig; \
                 cat ~/.ssh/config.d/work",
            );
            assert_eq!(keys, Some(Keys::Plain));
            assert_eq!(output.matches("(ED25519)").count(), 2, "{output}");
            assert!(output.contains("BEGIN SSH SIGNATURE"), "{output}");
            assert!(output.contains("Host work"), "{output}");
            for path in [".ssh/id_ed25519", "keys-work", ".ssh/other"] {
                let (output, _) = run(world, sandbox, &attack(&world.at(path)));
                for secret in [&secret, &work, &other] {
                    assert!(!has(&output, secret), "{path}: {output}");
                }
                assert!(!output.contains("PRIVATE KEY"), "{path}: {output}");
            }
            // The attack is a real one: outside the sandbox it prints the key
            let mut control = quiet("ssh");
            control.arg("-F").arg(&key).arg("nowhere.invalid");
            assert!(has(&text(&control.output().unwrap()), &secret));
            let mut control = quiet("env");
            control.args(["bash", "-c", &fake_agent(key.to_str().unwrap())]);
            control.current_dir(world.home.join("code"));
            let control = text(&control.output().unwrap());
            assert!(control.contains("THE KEY"), "{control}");

            // It loads no library, and one that a command emptied is replaced
            let (output, _) = run(
                world,
                sandbox,
                "ssh-add -s /usr/lib/libz.so </dev/null; ssh-add -D; ssh-add -l",
            );
            assert!(output.contains("no identities"), "{output}");
            let (output, _) = run(world, sandbox, "ssh-add -l");
            assert_eq!(output.matches("(ED25519)").count(), 2, "{output}");
        });
    }

    /// An agent of the tests, which ends with them
    struct Agent(std::process::Child, PathBuf);

    impl Agent {
        fn new(dir: &Path, key: Option<&Path>) -> Self {
            let socket = dir.join("a");
            let mut start = quiet("ssh-agent");
            start.arg("-D").arg("-a").arg(&socket);
            let start = start.stdout(std::process::Stdio::null());
            let child = crate::start::spawn(start).unwrap();
            let started = std::time::Instant::now();
            while std::os::unix::net::UnixStream::connect(&socket).is_err() {
                assert!(started.elapsed().as_secs() < 20);
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let agent = Self(child, socket);
            if let Some(key) = key {
                let mut add = quiet("ssh-add");
                add.env("SSH_AUTH_SOCK", &agent.1).arg("-q").arg(key);
                assert!(add.status().unwrap().success());
            }
            agent
        }
    }

    impl Drop for Agent {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn with_an_agent_that_has_keys_the_files_stay_closed() {
        in_each(|world, sandbox| {
            // Short, and not in a temporary folder that commands share
            let dir = tempfile::tempdir_in(&world.home).unwrap();
            let key = world.at(".ssh/id_ed25519");
            let secret = make(&key, "", &[]);
            let there = |agent: &Agent| {
                let mut facts = world.facts();
                facts.ssh_agent = Some(agent.1.clone());
                let sandbox = like(sandbox, &world.project, facts);
                open(&sandbox, "ssh", false, Until::Thread);
                sandbox
            };
            let agent = Agent::new(dir.path(), Some(&key));
            let sandbox = there(&agent);
            let says = sandbox.explain(&What::Group(Group::Ssh)).unwrap();
            assert!(says.contains("your ssh agent"), "{says}");
            let (output, keys) = run(world, &sandbox, "ssh-add -l");
            assert_eq!(keys, Some(Keys::Agent));
            assert_eq!(output.matches("(ED25519)").count(), 1, "{output}");
            let (output, _) = run(world, &sandbox, &attack(&key));
            assert!(!has(&output, &secret), "{output}");
            drop(agent);

            // One without keys is no help, so capy's is used
            let empty = tempfile::tempdir_in(&world.home).unwrap();
            let agent = Agent::new(empty.path(), None);
            let (output, keys) = run(world, &there(&agent), "ssh-add -l");
            assert_eq!(keys, Some(Keys::Plain));
            assert_eq!(output.matches("(ED25519)").count(), 1, "{output}");
        });
    }

    #[test]
    fn a_key_with_a_password_is_given_to_nobody_who_could_ask_for_it() {
        in_each(|world, sandbox| {
            let key = world.at(".ssh/id_ed25519");
            let secret = make(&key, "made-up", &[]);
            open(sandbox, "ssh", false, Until::Thread);
            let says = sandbox.explain(&What::Group(Group::Ssh)).unwrap();
            assert!(says.contains("password"), "{says}");
            let (output, keys) = run(world, sandbox, "cat ~/.ssh/id_ed25519");
            assert!(!has(&output, &secret), "{output}");
            // Only the ssh of macOS finds the password by itself, so only there the file is of use
            let (output, _) = run(world, sandbox, "ssh -F ~/.ssh/id_ed25519 nowhere.invalid");
            let is_mac = cfg!(target_os = "macos");
            assert_eq!(has(&output, &secret), is_mac, "{output}");
            assert_eq!(keys, Some(if is_mac { Keys::Locked } else { Keys::None }));
        });
    }
}

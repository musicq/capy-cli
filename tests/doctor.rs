//! `capy doctor` as a real process, in made-up homes that are broken in many ways. It must always answer, change nothing
//! and show nothing that is a secret. With processes of a thread that run: tests/daemon.rs.
#![cfg(unix)]

use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::SystemTime;

#[path = "shared/not_tested.rs"]
mod not_tested;

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> Self {
        // Short, for the sockets
        let dir = tempfile::Builder::new().prefix("cp").tempdir_in("/tmp");
        let world = Self { dir: dir.unwrap() };
        fs::create_dir_all(world.path("me/work")).unwrap();
        world
    }

    /// With a capy home and this config, which only its owner can read
    fn with_config(config: &str) -> Self {
        let world = Self::new();
        world.write("me/.capy/config.toml", config);
        for (path, mode) in [("me/.capy", 0o700), ("me/.capy/config.toml", 0o600)] {
            world.chmod(path, mode);
        }
        world
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn chmod(&self, name: &str, mode: u32) {
        fs::set_permissions(self.path(name), fs::Permissions::from_mode(mode)).unwrap();
    }

    /// Nothing of the environment of whoever runs the tests but PATH
    fn doctor(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_capy"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path("me"))
            .env("CAPY_NO_UPDATE", "1")
            .current_dir(self.path("me/work"))
            .arg("doctor")
            .stdin(Stdio::null());
        command
    }

    /// Every file and folder, with what could show that something was done to it
    fn state(&self) -> BTreeMap<PathBuf, (u32, SystemTime, Vec<u8>)> {
        fn walk(dir: &Path, found: &mut BTreeMap<PathBuf, (u32, SystemTime, Vec<u8>)>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let meta = path.symlink_metadata().unwrap();
                let bytes = meta.is_file().then(|| fs::read(&path).unwrap());
                let state = (meta.permissions().mode(), meta.modified().unwrap());
                found.insert(path.clone(), (state.0, state.1, bytes.unwrap_or_default()));
                if meta.is_dir() {
                    walk(&path, found);
                }
            }
        }
        let mut found = BTreeMap::new();
        walk(self.dir.path(), &mut found);
        found
    }
}

fn page(output: &Output) -> String {
    assert_eq!(String::from_utf8_lossy(&output.stderr), "");
    let page = String::from_utf8(output.stdout.clone()).unwrap();
    // The exit code says the same as the page
    let is_broken = page.lines().any(|line| line.starts_with('✗'));
    assert_eq!(output.status.code(), Some(is_broken.into()), "{page}");
    page
}

/// The lines about one thing, as `mark text`
fn about(page: &str, name: &str) -> Vec<String> {
    let line = |line: &str| {
        let (mark, rest) = line.split_once(' ')?;
        let text = rest.strip_prefix(name)?;
        text.starts_with("  ")
            .then(|| format!("{mark} {}", text.trim()))
    };
    page.lines().filter_map(line).collect()
}

fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

#[test]
fn a_new_user_with_a_key_is_told_that_everything_works_and_gets_no_files() {
    let world = World::new();
    let before = world.state();
    let mut doctor = world.doctor();
    let page = page(
        &doctor
            .env("DEEPSEEK_API_KEY", "sk-very-secret")
            .output()
            .unwrap(),
    );
    assert_eq!(world.state(), before);
    assert_eq!(about(&page, "home"), ["✓ ~/.capy, not made yet"]);
    assert_eq!(about(&page, "model"), ["✓ deepseek/deepseek-flash"]);
    assert_eq!(
        about(&page, "key deepseek"),
        ["✓ key from DEEPSEEK_API_KEY"]
    );
    assert_eq!(about(&page, "processes"), ["✓ none runs in the background"]);
    assert_eq!(about(&page, "crashes"), ["✓ no report"]);
    assert!(!page.contains("very-secret"), "{page}");
    // Not a terminal
    assert!(!page.contains('\x1b'), "{page}");
    // All the texts begin in the same column
    let column = |line: &str| line.rfind("  ").map(|at| line[..at].chars().count());
    let columns: Vec<_> = page.lines().take(4).map(column).collect();
    assert!(columns.windows(2).all(|two| two[0] == two[1]), "{page}");
}

#[test]
fn it_shows_no_secret_of_the_config() {
    let config = r#"
        model = "mine/large"
        [providers.mine]
        api_key = "SECRET-key"
        base_url = "https://mine.example/SECRET-path"
        [[models]]
        provider = "mine"
        id = "large"
        api = "openai"
        [mcp_servers.github]
        command = "SECRET-command"
        args = ["--token", "SECRET-arg"]
        env = { GITHUB_TOKEN = "SECRET-env" }
        [mcp_servers.docs]
        url = "https://me:SECRET-password@example.com/mcp"
        headers = { "X-Api-Key" = "SECRET-header" }
        enabled = false
        [mcp_servers.wrong]
        command = "SECRET-both"
        url = "https://SECRET-url.example"
    "#;
    let world = World::with_config(config);
    let run = |world: &World| {
        let mut doctor = world.doctor();
        let proxy = "http://me:SECRET-proxy@proxy.example:3128";
        let page = page(&doctor.env("HTTPS_PROXY", proxy).output().unwrap());
        assert!(!page.contains("SECRET"), "{page}");
        assert!(!page.contains("example"), "{page}");
        // The path with the user's name isn't there either
        assert!(!page.contains(world.dir.path().to_str().unwrap()), "{page}");
        page
    };
    let shown = run(&world);
    assert_eq!(about(&shown, "config"), ["✓ ~/.capy/config.toml"]);
    assert_eq!(about(&shown, "key mine"), ["✓ key in the config file"]);
    let servers = about(&shown, "MCP");
    assert_eq!(servers[0], "✓ docs (off), github (not started here)");
    assert!(servers[1].starts_with("! `wrong`: set either"), "{shown}");

    // Others can read it
    world.chmod("me/.capy", 0o755);
    world.chmod("me/.capy/config.toml", 0o644);
    let shown = run(&world);
    let told = "! there is a key in it, and others can read it: chmod 600 ~/.capy/config.toml";
    assert_eq!(about(&shown, "config")[1], told);

    // A file that isn't TOML any more: the message quotes nothing
    world.write(
        "me/.capy/config.toml",
        &config.replace("\"SECRET-key\"", "SECRET-key"),
    );
    let shown = run(&world);
    assert!(about(&shown, "config")[0].starts_with("✗ ~/.capy/config.toml, line 4: "));
    assert!(
        about(&shown, "model")[0].starts_with("! not known"),
        "{shown}"
    );
}

#[test]
fn it_answers_without_a_home_a_folder_or_any_program() {
    let world = World::new();
    let nothing = world.path("nothing");
    fs::create_dir(&nothing).unwrap();
    let mut doctor = world.doctor();
    doctor.env_remove("HOME").env("PATH", &nothing);
    let output = doctor.output().unwrap();
    let page = page(&output);
    assert!(
        about(&page, "home")[0].starts_with("✗ none: neither HOME"),
        "{page}"
    );
    assert!(about(&page, "git")[0].starts_with("! not found"), "{page}");
    assert!(page.lines().last().unwrap().contains("problem"), "{page}");
}

#[test]
fn a_folder_that_cannot_be_written_is_a_problem() {
    if is_root() {
        not_tested::not_tested("root can write everywhere");
        return;
    }
    let world = World::with_config("");
    let home = |world: &World| about(&page(&world.doctor().output().unwrap()), "home");
    world.chmod("me/.capy", 0o500);
    assert_eq!(home(&world), ["✗ ~/.capy isn't writable"]);
    world.chmod("me/.capy", 0o777);
    assert!(home(&world)[0].contains("can be written by other users"));
    world.chmod("me/.capy", 0o700);
    assert_eq!(home(&world), ["✓ ~/.capy, mode 700"]);
    fs::create_dir(world.path("me/.capy/threads")).unwrap();
    world.chmod("me/.capy/threads", 0o500);
    assert_eq!(home(&world), ["✗ ~/.capy/threads isn't writable"]);
    // There is none, and it can't be made
    let world = World::new();
    world.chmod("me", 0o500);
    assert_eq!(home(&world), ["✗ ~/.capy can't be made: ~ isn't writable"]);
    world.chmod("me", 0o700);
}

#[test]
fn a_git_that_hangs_is_given_up_and_ended() {
    let world = World::new();
    let pid = world.path("pid");
    world.write(
        "bin/git",
        &format!(
            "#!/bin/sh\n[ \"$1\" = once ] && exit\necho $$ > '{}'\nsleep 600\n",
            pid.display()
        ),
    );
    world.chmod("bin/git", 0o755);
    // macOS looks at a new program when it is started first. On a busy machine that takes longer than doctor waits.
    // Linux doesn't start it while another test's process, not yet a program of its own, has it open for writing
    let once = loop {
        match Command::new(world.path("bin/git")).arg("once").status() {
            Err(e) if e.kind() == ErrorKind::ExecutableFileBusy => std::thread::yield_now(),
            once => break once.unwrap(),
        }
    };
    assert!(once.success());
    let path = format!("{}:/usr/bin:/bin", world.path("bin").display());
    let page = page(&world.doctor().env("PATH", path).output().unwrap());
    assert_eq!(about(&page, "git"), ["✗ doesn't answer"]);
    let pid: i32 = fs::read_to_string(pid).unwrap().trim().parse().unwrap();
    let pid = rustix::process::Pid::from_raw(pid).unwrap();
    assert!(rustix::process::test_kill_process(pid).is_err());
}

#[test]
fn a_process_that_hangs_or_is_old_is_told_and_a_dead_one_is_not() {
    let world = World::with_config("");
    let threads = [
        "01a2c2f9-24ab-715e-a569-82817117e491",
        "01a2c2f9-24ab-715e-a569-82817117e492",
    ];
    let run = |id: &str, extension: &str| world.path(&format!("me/.capy/run/{id}.{extension}"));
    fs::create_dir(world.path("me/.capy/run")).unwrap();
    for id in threads {
        let info = format!(
            r#"{{"thread":"{id}","pid":4242,"version":"0.0.1","protocol":{{"min":1,"max":1}},"socket":"{}","state":"idle","started_ms":1}}"#,
            run(id, "sock").display()
        );
        fs::write(run(id, "json"), info).unwrap();
        fs::write(run(id, "lock"), "").unwrap();
    }
    // The first one's lock is held, by this test. It listens and never answers. Nobody has the other's
    let lock = fs::File::open(run(threads[0], "lock")).unwrap();
    lock.lock().unwrap();
    let _listener = UnixListener::bind(run(threads[0], "sock")).unwrap();
    let before = world.state();
    let page = page(&world.doctor().output().unwrap());
    let expected = [
        "! 1 in the background, capy 0.0.1. 1 older than this capy",
        "✗ process 4242 doesn't answer. To end it: capy threads stop 01a2c2f924ab --force",
    ];
    assert_eq!(about(&page, "processes"), expected);
    // The files of the dead one stay too: cleaning up isn't its job
    assert_eq!(world.state(), before);
}

#[test]
fn the_newest_crash_report_is_named() {
    let world = World::with_config("");
    for name in [
        "crash-20261229-211530.txt",
        "crash-20261230-080000.txt",
        "daemon.log",
    ] {
        world.write(&format!("me/.capy/logs/{name}"), "SECRET");
    }
    let page = page(&world.doctor().output().unwrap());
    let expected = "! 2 reports, the newest: ~/.capy/logs/crash-20261230-080000.txt";
    assert_eq!(about(&page, "crashes"), [expected]);
    assert!(!page.contains("SECRET"));
}

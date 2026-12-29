//! Run the real binary with and without CAPY_HOME. Every directory, HOME included, is a temporary one.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Sandbox {
    dir: tempfile::TempDir,
}

impl Sandbox {
    /// `$HOME/.capy` and `capy/` each get a config with an unknown startup model (the warning on stderr names the
    /// file) and one skill
    fn new() -> Self {
        let sandbox = Self {
            dir: tempfile::tempdir().unwrap(),
        };
        fs::create_dir_all(sandbox.path("work")).unwrap();
        for (root, name) in [("home/.capy", "from-home"), ("capy", "from-capy-home")] {
            let skill = sandbox.path(root).join("skills").join(name);
            fs::create_dir_all(&skill).unwrap();
            fs::write(
                skill.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Desc.\n---\nBody\n"),
            )
            .unwrap();
            fs::write(
                sandbox.path(root).join("config.toml"),
                format!("model = \"none/{name}\"\n"),
            )
            .unwrap();
        }
        sandbox
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// `capy -p` with a clean environment. The scripted model fails the run unless `skill` is in the system prompt
    fn run(&self, capy_home: Option<&Path>, skill: &str) -> Output {
        let script = format!(
            r#"{{"expect":{{"system_contains":"<name>{skill}</name>"}},"events":[{{"text":"ok"}}]}}"#
        );
        self.run_script(capy_home, &script)
    }

    fn run_script(&self, capy_home: Option<&Path>, lines: &str) -> Output {
        let script = self.path("script.jsonl");
        fs::write(&script, lines).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_capy"));
        command
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path("home"))
            .env("CAPY_TEST_LLM_SCRIPT", &script)
            .current_dir(self.path("work"))
            .args(["-p", "hi"])
            .stdin(Stdio::null());
        if let Some(capy_home) = capy_home {
            command.env("CAPY_HOME", capy_home);
        }
        command.output().unwrap()
    }
}

/// The run used the files under `used` and nothing under `other`
fn assert_used(
    sandbox: &Sandbox,
    output: &Output,
    (used, name): (&str, &str),
    other: (&str, &str),
) {
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    // Below HOME it is written with ~
    let config = match used.strip_prefix("home/") {
        Some(below) => format!("~/{below}/config.toml"),
        None => sandbox.path(used).join("config.toml").display().to_string(),
    };
    assert!(stderr.contains(&config), "{stderr}");
    assert!(stderr.contains(&format!("none/{name}")), "{stderr}");
    assert!(!stderr.contains(other.1), "{stderr}");
    assert!(sandbox.path(used).join("threads").is_dir());
    let mut left: Vec<_> = fs::read_dir(sandbox.path(other.0))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    left.sort();
    assert_eq!(left, ["config.toml", "skills"]);
}

const HOME: (&str, &str) = ("home/.capy", "from-home");
const CAPY: (&str, &str) = ("capy", "from-capy-home");

#[test]
fn capy_home_replaces_the_default_root() {
    let sandbox = Sandbox::new();
    let output = sandbox.run(Some(&sandbox.path("capy")), CAPY.1);
    assert_used(&sandbox, &output, CAPY, HOME);
}

#[test]
fn unset_and_empty_mean_dot_capy_in_home() {
    for unset in [None, Some(Path::new(""))] {
        let sandbox = Sandbox::new();
        let output = sandbox.run(unset, HOME.1);
        assert_used(&sandbox, &output, HOME, CAPY);
    }
}

/// capy reads the user's own instructions, and nothing that the model runs can
#[test]
fn the_users_own_instructions_are_in_the_prompt_although_capys_folder_is_closed() {
    let sandbox = Sandbox::new();
    let home = sandbox.path("home/.capy");
    fs::write(home.join("AGENTS.md"), "Answer in Welsh.\n").unwrap();
    let block = r#"<agents_md path=\"~/.capy/AGENTS.md\">\nAnswer in Welsh.\n</agents_md>"#;
    let file = home.join("AGENTS.md");
    let output = sandbox.run_script(
        None,
        &format!(
            r#"{{"expect":{{"system_contains":"{block}"}},"events":[{{"tool_call":{{"id":"c1","name":"read_file","arguments":{{"path":"{}"}}}}}}]}}
{{"expect":{{"tool_result_contains":"capy's own folder"}},"events":[{{"text":"ok"}}]}}"#,
            file.display()
        ),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
}

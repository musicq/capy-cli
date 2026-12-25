//! Things that are more than a path, so they have a name: `/allow ssh` (docs/design/sandbox.md, section 5).

use std::path::{Path, PathBuf};

use super::Facts;
use super::rules::{Rule, real};
use super::ssh::{self, Ssh};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Group {
    Ssh,
    Gpg,
    Keychain,
    Gh,
    Docker,
    Clipboard,
    Apps,
    /// The folders that tools are installed in, for writing. Only for a command the user approved
    Tools,
}

/// Those the user can name
pub const GROUPS: &[Group] = if cfg!(target_os = "macos") {
    &[
        Group::Ssh,
        Group::Gpg,
        Group::Keychain,
        Group::Gh,
        Group::Docker,
        Group::Clipboard,
        Group::Apps,
    ]
} else {
    &[Group::Ssh, Group::Gpg, Group::Gh, Group::Docker]
};

/// What a group opens
#[derive(Debug, Default)]
pub struct Opened {
    pub rules: Vec<Rule>,
    /// Unix sockets to connect to: these, and what is in them if they are folders
    pub sockets: Vec<PathBuf>,
    /// Files that only these programs may read
    pub keys: Vec<Keys>,
    pub ssh: Option<Ssh>,
    /// What has to run already: one started in the sandbox couldn't read the keys
    pub starts: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keys {
    pub paths: Vec<PathBuf>,
    pub programs: Vec<PathBuf>,
}

impl Group {
    pub fn name(self) -> &'static str {
        match self {
            Self::Ssh => "ssh",
            Self::Gpg => "gpg",
            Self::Keychain => "keychain",
            Self::Gh => "gh",
            Self::Docker => "docker",
            Self::Clipboard => "clipboard",
            Self::Apps => "apps",
            Self::Tools => "tool folders",
        }
    }

    pub fn find(name: &str) -> Option<Self> {
        let mut groups = GROUPS.iter().copied();
        groups.find(|group| group.name().eq_ignore_ascii_case(name))
    }

    /// Groups that come with it
    pub fn with(self) -> &'static [Group] {
        match self {
            Self::Gh if cfg!(target_os = "macos") => &[Group::Keychain],
            _ => &[],
        }
    }

    pub fn opens_variable(self, name: &str) -> bool {
        match self {
            Self::Ssh => name == super::env::SSH_AGENT,
            Self::Gh => matches!(
                name,
                "GH_TOKEN" | "GITHUB_TOKEN" | "GH_ENTERPRISE_TOKEN" | "GITHUB_ENTERPRISE_TOKEN"
            ),
            _ => false,
        }
    }

    pub fn opens(self, facts: &Facts, installs: &[PathBuf]) -> Opened {
        let mut opened = Opened::default();
        let Some(home) = facts.homes.first() else {
            return opened;
        };
        match self {
            Self::Ssh => ssh(home, facts, &mut opened),
            Self::Gpg => gpg(home, facts, &mut opened),
            Self::Keychain => {
                let dir = home.join("Library/Keychains");
                opened.rules.push(Rule::open(dir, true));
            }
            Self::Gh => {
                for dir in [".config/gh", ".local/state/gh", ".local/share/gh"] {
                    opened.rules.push(Rule::open(home.join(dir), true));
                }
            }
            Self::Docker => {
                opened.rules.push(Rule::open(home.join(".docker"), false));
                let host = facts.docker.as_deref();
                let host = host.and_then(|host| host.strip_prefix("unix://"));
                opened.sockets.extend(host.map(PathBuf::from));
                opened.sockets.push("/var/run/docker.sock".into());
                if let Some(runtime) = &facts.runtime {
                    opened.sockets.push(runtime.join("docker.sock"));
                    opened.sockets.push(runtime.join("podman/podman.sock"));
                }
                for dir in [".docker/run", ".orbstack/run", ".colima", ".rd", ".lima"] {
                    opened.sockets.push(home.join(dir));
                }
            }
            Self::Clipboard | Self::Apps => {}
            Self::Tools => {
                let rules = installs.iter().map(|dir| Rule::open(dir, true));
                opened.rules.extend(rules);
            }
        }
        // `/var/run/docker.sock` is a link to where it is
        let real: Vec<PathBuf> = opened
            .sockets
            .iter()
            .filter_map(|path| real(path))
            .collect();
        opened.sockets.extend(real);
        opened.sockets.sort_unstable();
        opened.sockets.dedup();
        opened
    }
}

/// `known_hosts`, the config and public keys can be read. The keys only through an agent (ssh.rs)
fn ssh(home: &Path, facts: &Facts, opened: &mut Opened) {
    let dir = home.join(".ssh");
    let mut keys: Vec<PathBuf> = ssh::NAMES.iter().map(|name| dir.join(name)).collect();
    let entries = std::fs::read_dir(&dir).into_iter().flatten().flatten();
    for entry in entries {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let public = name.ends_with(".pub")
            || ["known_hosts", "config", "allowed_signers"]
                .iter()
                .any(|start| name.starts_with(start));
        if public {
            opened.rules.push(Rule::open(entry.path(), false));
        }
    }
    let mut agents: Vec<PathBuf> = facts.ssh_agent.iter().cloned().collect();
    let (mut configs, mut done) = (vec![dir.join("config")], 0);
    while let Some(config) = configs.pop() {
        done += 1;
        let Ok(text) = std::fs::read_to_string(&config) else {
            continue;
        };
        for line in text.lines() {
            let line = line.trim().replacen('=', " ", 1);
            let Some((name, value)) = line.split_once(char::is_whitespace) else {
                continue;
            };
            let value = value.trim().trim_matches('"');
            let below_home = ["~/", "%d/", "${HOME}/"]
                .iter()
                .find_map(|start| value.strip_prefix(start));
            let path = match below_home {
                Some(rest) => home.join(rest),
                None => dir.join(value),
            };
            if home.starts_with(&path) {
                continue;
            }
            match name.to_ascii_lowercase().as_str() {
                "include" if done < 20 => {
                    for path in matching(&path) {
                        opened.rules.push(Rule::open(path.clone(), false));
                        configs.push(path);
                    }
                }
                "identityfile" => {
                    let public = PathBuf::from(format!("{}.pub", path.display()));
                    opened.rules.push(Rule::open(public, false));
                    keys.push(path);
                }
                "certificatefile" | "userknownhostsfile" if ssh::is_locked(&path).is_none() => {
                    opened.rules.push(Rule::open(path, false));
                }
                "identityagent" => agents.push(path),
                _ => {}
            }
        }
    }
    opened.sockets.extend(agents.iter().cloned());
    let program = |name: &str| {
        let mut found = programs(facts, &[name], "/usr/bin").into_iter();
        found.rfind(|program| program.is_file()).unwrap_or_default()
    };
    let mut found = Ssh {
        agents,
        agent: program("ssh-agent"),
        add: program("ssh-add"),
        run: facts
            .capy
            .first()
            .map(|dir| dir.join("run"))
            .unwrap_or_default(),
        ..Ssh::default()
    };
    for key in keys.iter().filter_map(|path| real(path)) {
        let list = match ssh::is_locked(&key) {
            Some(true) => &mut found.locked,
            Some(false) => &mut found.plain,
            None => continue,
        };
        if !list.contains(&key) {
            list.push(key);
        }
    }
    // Open to them only while there is nothing better ([`super::Plan::prepare`])
    opened.keys.push(Keys {
        paths: found.locked.clone(),
        programs: programs(facts, &["ssh", "ssh-keygen", "ssh-add"], "/usr/bin"),
    });
    opened.ssh = Some(found);
}

/// The files that a path with `*` in its last part stands for
fn matching(path: &Path) -> Vec<PathBuf> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let Some((start, end)) = name.split_once('*') else {
        return vec![path.to_path_buf()];
    };
    let entries = path.parent().and_then(|dir| std::fs::read_dir(dir).ok());
    let mut found: Vec<PathBuf> = entries
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let fits = name.len() >= start.len() + end.len();
            fits && !name.starts_with('.') && name.starts_with(start) && name.ends_with(end)
        })
        .map(|entry| entry.path())
        .filter(|path| ssh::is_locked(path).is_none())
        .collect();
    found.sort_unstable();
    found.truncate(20);
    found
}

fn gpg(home: &Path, facts: &Facts, opened: &mut Opened) {
    let dir = facts.gnupg.clone().unwrap_or_else(|| home.join(".gnupg"));
    opened.rules.push(Rule::open(&dir, true));
    // The keys themselves: the agent reads them, and capy starts that outside ([`Opened::starts`])
    for name in ["private-keys-v1.d", "secring.gpg", "openpgp-revocs.d"] {
        let path = dir.join(name);
        opened
            .rules
            .push(Rule::closed(path, super::Why::Keys(Group::Gpg)));
    }
    if dir.is_dir() {
        let mut found = programs(facts, &["gpgconf"], "/usr/bin").into_iter();
        opened.starts = found.rfind(|program| program.is_file());
    }
    opened.sockets.push(dir);
    // Where Linux has the agent's socket. A program looks whether the folder is there
    if let Some(runtime) = &facts.runtime {
        let dir = runtime.join("gnupg");
        opened.rules.push(Rule::open(&dir, false));
        opened.sockets.push(dir);
    }
}

/// Where the system has these programs, and where `PATH` finds them if a command can't replace them there
fn programs(facts: &Facts, names: &[&str], system: &str) -> Vec<PathBuf> {
    let mut programs = Vec::new();
    for name in names {
        programs.push(Path::new(system).join(name));
        let found = facts.path.iter().map(|dir| dir.join(name));
        let found = found.filter_map(|path| path.canonicalize().ok()).next();
        // Only outside the folders of people, where nothing of this can be planted
        let safe = ["/usr/", "/opt/", "/bin/"];
        programs.extend(found.filter(|path| safe.iter().any(|dir| path.starts_with(dir))));
    }
    programs.sort_unstable();
    programs.dedup();
    programs
}

/// What an approved command gets besides: the credentials of the tool it runs (section 6)
pub fn for_approval(reason: &str) -> &'static [&'static str] {
    match reason {
        "pushes to a remote"
        | "creates a release"
        | "merges a pull request"
        | "deletes a repository" => &["ssh", "gpg", "gh", "keychain"],
        "publishes a package" => &["~/.npmrc", "$NPM_TOKEN", "$NODE_AUTH_TOKEN"],
        "publishes a crate" => &["~/.cargo/credentials.toml", "$CARGO_REGISTRY_TOKEN"],
        "pushes an image to a registry" => &["docker", "keychain"],
        "changes a Kubernetes cluster" => &["~/.kube", "~/.aws", "~/.config/gcloud"],
        "changes infrastructure" => &[
            "~/.terraform.d",
            "~/.aws",
            "~/.config/gcloud",
            "$AWS_ACCESS_KEY_ID",
            "$AWS_SECRET_ACCESS_KEY",
            "$AWS_SESSION_TOKEN",
        ],
        "installs a program globally"
        | "installs packages globally"
        | "changes Homebrew packages" => &["tool folders"],
        _ => &[],
    }
}

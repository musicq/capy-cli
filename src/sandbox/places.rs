//! The folders that are open or closed for every project (docs/design/sandbox.md, section 2).

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use super::rules::{Rule, Why, real, real_unless_planted};
use super::{Facts, Group, project::Project};

/// Where people and disks have their folders
const OTHERS: &[&str] = if cfg!(target_os = "macos") {
    &["/Users", "/Volumes"]
} else {
    // The last has the sockets of the user's other programs, one of which starts programs outside
    &[
        "/home",
        "/root",
        "/media",
        "/mnt",
        "/run/media",
        "/run/user",
    ]
};

/// In the home folder, for reading and writing. Links aren't followed: a command could have put one there
const CACHES: &[&str] = &[
    ".cache",
    "Library/Caches",
    ".cargo/registry",
    ".cargo/git",
    ".cargo/.package-cache",
    ".cargo/.package-cache-mutate",
    ".cargo/.global-cache",
    ".npm",
    ".yarn/berry",
    ".pnpm-store",
    "Library/pnpm/store",
    "Library/pnpm/package-manager-store",
    ".local/share/pnpm/store",
    ".local/share/pnpm/package-manager-store",
    ".bun/install/cache",
    "go",
    ".m2/repository",
    ".gradle/caches",
    ".gradle/wrapper",
    ".gradle/daemon",
    ".gradle/native",
    ".nuget/packages",
    ".pub-cache",
];

/// Those of [`CACHES`] and in them that a tool makes when it is first used, by the program that is there then. In
/// Linux only what exists can be opened, so capy makes them. The last ones are files
#[cfg(target_os = "linux")]
const MADE: &[(&str, &[&str])] = &[
    ("sh", &[".cache"]),
    ("cargo", &[".cargo/registry", ".cargo/git"]),
    ("npm", &[".npm"]),
    ("yarn", &[".yarn/berry"]),
    ("pnpm", &[".local/share/pnpm/store"]),
    ("bun", &[".bun/install/cache"]),
    ("go", &["go/pkg", "go/bin"]),
    ("mvn", &[".m2/repository"]),
    (
        "gradle",
        &[
            ".gradle/caches",
            ".gradle/wrapper",
            ".gradle/daemon",
            ".gradle/native",
        ],
    ),
    ("dotnet", &[".nuget/packages"]),
    ("dart", &[".pub-cache"]),
];
#[cfg(target_os = "linux")]
const MADE_FILES: &[(&str, &[&str])] = &[(
    "cargo",
    &[
        ".cargo/.package-cache",
        ".cargo/.package-cache-mutate",
        ".cargo/.global-cache",
    ],
)];

/// Make the caches of the tools that are installed
#[cfg(target_os = "linux")]
pub fn make_caches(facts: &Facts) {
    let Some(home) = facts.homes.first().filter(|home| home.is_dir()) else {
        return;
    };
    let is_there = |program: &str| facts.path.iter().any(|dir| dir.join(program).is_file());
    for (_, dirs) in MADE.iter().filter(|(program, _)| is_there(program)) {
        for dir in *dirs {
            let dir = home.join(dir);
            // As the tools make them. Through a link that a command put there it would be made elsewhere
            let real = real(&dir).is_some_and(|real| real == dir);
            if real && let Err(e) = std::fs::create_dir_all(&dir) {
                tracing::debug!("no {}: {e}", dir.display());
            }
        }
    }
    for (_, files) in MADE_FILES.iter().filter(|(program, _)| is_there(program)) {
        for file in *files {
            // Fails when it is there, or a link
            let _ = std::fs::File::create_new(home.join(file));
        }
    }
}

/// In a cache, but not one
const CLOSED_IN_CACHES: &[&str] = &[
    ".cache/huggingface/token",
    ".cache/huggingface/stored_tokens",
    "Library/Caches/Google",
    "Library/Caches/Firefox",
    "Library/Caches/Mozilla",
    "Library/Caches/com.apple.Safari",
    "Library/Caches/BraveSoftware",
    "Library/Caches/Microsoft Edge",
    "Library/Caches/com.microsoft.edgemac",
    "Library/Caches/company.thebrowser.Browser",
];

/// In a cache, for reading: often in `PATH`, where a program would run outside later
const PROGRAMS_IN_CACHES: &[&str] = &["go/bin"];

/// In the home folder, for reading: where tools are installed, and settings without which they stop
const TOOLS: &[&str] = &[
    ".rustup",
    ".cargo/bin",
    ".cargo/env",
    ".cargo/config.toml",
    ".cargo/config",
    ".local/bin",
    ".local/lib",
    ".local/pipx",
    ".local/share/pipx",
    ".local/share/uv/tools",
    ".local/share/uv/python",
    ".local/share/mise",
    ".local/share/pnpm",
    ".local/share/fnm",
    ".local/share/virtualenvs",
    ".local/state/fnm_multishells",
    "Library/pnpm",
    "Library/Python",
    "Library/Application Support/fnm",
    "Library/Application Support/go",
    ".nvm",
    ".volta",
    ".asdf",
    ".rbenv",
    ".pyenv",
    ".sdkman",
    ".bun",
    ".deno",
    ".ghcup",
    ".opam",
    ".elan",
    ".juliaup",
    ".dotnet",
    ".nix-profile",
    ".local/state/nix",
    ".fonts",
    ".local/share/fonts",
    ".config/fontconfig",
    ".gitconfig",
    ".config/git",
    ".terminfo",
    ".CFUserTextEncoding",
];

/// What a global install writes, besides the folders of [`TOOLS`] and those in `PATH`
const INSTALLS: &[&str] = &["/usr/local", "/opt/homebrew", "/home/linuxbrew"];
const INSTALLS_HOME: &[&str] = &[
    ".cargo/bin",
    ".cargo/.crates.toml",
    ".cargo/.crates2.json",
    "go/bin",
    ".local/bin",
    ".local/lib",
    ".local/pipx",
    ".local/share/pipx",
    ".local/share/uv/tools",
    ".local/share/pnpm",
    "Library/pnpm",
    "Library/Logs/Homebrew",
];

/// A `bin` in one of these says nothing about the folder: only the `bin` itself opens
const NOT_A_TOOL: &[&str] = &[
    ".local",
    ".config",
    ".cargo",
    ".docker",
    ".aws",
    ".kube",
    ".ssh",
    ".gnupg",
    ".capy",
    "Library",
    "Documents",
    "Desktop",
    "Downloads",
    "Pictures",
    "Movies",
    "Music",
    "Public",
    "Applications",
    "Dropbox",
];

/// Everything but the project and what the user opens, made once for a session
#[derive(Debug, Clone)]
pub struct Places {
    /// Before the project and what is opened
    pub first: Vec<Rule>,
    /// Folders of tools, which a global install may change
    pub installs: Vec<PathBuf>,
    /// Folders that commands can write and that a link must not replace
    pub roots: Vec<PathBuf>,
    pub temps: Vec<PathBuf>,
    /// Closed folders that caches are in. Commands may make them if they aren't there, and nothing else in them
    pub above: Vec<PathBuf>,
}

/// The user's temporary and cache folder. macOS has them per user, and programs ask the system for them
fn system_temps() -> &'static [PathBuf] {
    static TEMPS: OnceLock<Vec<PathBuf>> = OnceLock::new();
    TEMPS.get_or_init(|| {
        let mut temps: Vec<PathBuf> = ["/tmp", "/var/tmp"]
            .iter()
            .filter_map(|dir| Path::new(dir).canonicalize().ok())
            .collect();
        #[cfg(target_os = "macos")]
        {
            use nix::libc::{_CS_DARWIN_USER_CACHE_DIR, _CS_DARWIN_USER_TEMP_DIR};
            let own = [_CS_DARWIN_USER_TEMP_DIR, _CS_DARWIN_USER_CACHE_DIR].map(system_dir);
            temps.extend(own.into_iter().flatten());
        }
        temps
    })
}

/// What `getconf` prints for the name, without the 3 ms that starting it takes
#[cfg(target_os = "macos")]
fn system_dir(name: nix::libc::c_int) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt as _;

    let mut path = [0u8; nix::libc::PATH_MAX as usize];
    // SAFETY: it writes no more than the length it is told, and ends what it writes with a zero
    let length = unsafe { nix::libc::confstr(name, path.as_mut_ptr().cast(), path.len()) };
    // With the zero. None at all is an error, and more than there is room for is a path that was cut
    if length == 0 || length > path.len() {
        return None;
    }
    Path::new(std::ffi::OsStr::from_bytes(&path[..length - 1]))
        .canonicalize()
        .ok()
}

impl Places {
    pub fn new(facts: &Facts, project: Option<&Project>) -> Self {
        let homes = &facts.homes;
        let holds_home = |dir: &Path| homes.iter().any(|home| home.starts_with(dir));
        let mut temps = system_temps().to_vec();
        if let Some(own) = &facts.temp
            && let Some(own) = real_unless_planted(own, &temps)
            && !holds_home(&own)
            && !temps.iter().any(|dir| own.starts_with(dir))
        {
            temps.push(own);
        }
        let home = homes.first();
        let caches: Vec<PathBuf> = home
            .iter()
            .flat_map(|home| CACHES.iter().map(|cache| home.join(cache)))
            .collect();
        let mut above: Vec<PathBuf> = caches
            .iter()
            .flat_map(|cache| cache.ancestors().skip(1))
            .filter(|dir| home.is_some_and(|home| dir.starts_with(home) && *dir != home))
            .map(Path::to_path_buf)
            .collect();
        above.sort_unstable();
        above.dedup();
        let project_dirs = project.iter().flat_map(|p| p.dirs());
        let mut roots: Vec<PathBuf> = caches.clone();
        roots.extend(project_dirs.map(Path::to_path_buf));
        let mut writable = roots.clone();
        writable.extend(temps.iter().cloned());

        let mut first: Vec<Rule> = temps.iter().map(|dir| Rule::open(dir, true)).collect();
        let others = OTHERS.iter().map(PathBuf::from);
        let closed: Vec<PathBuf> = others.chain(homes.iter().cloned()).collect();
        first.extend(closed.iter().map(|dir| Rule::closed(dir, Why::Outside)));
        // System folders are readable anyway
        let needs_rule = |path: &Path| closed.iter().any(|dir| path.starts_with(dir));

        let mut tools: Vec<PathBuf> = Vec::new();
        for home in homes {
            tools.extend(TOOLS.iter().map(|tool| home.join(tool)));
            tools.extend(git_includes(&home.join(".gitconfig"), home, 0));
            tools.extend([".agents/skills", ".claude/skills"].map(|dir| home.join(dir)));
        }
        tools.extend(facts.tools.iter().cloned());
        if cfg!(target_os = "linux") {
            tools.push("/home/linuxbrew/.linuxbrew".into());
            // On WSL it leads to a folder below `/mnt`
            tools.extend(Path::new("/etc/resolv.conf").canonicalize());
        }
        let mut installs = Vec::new();
        for dir in &facts.path {
            let Some(real) = real_unless_planted(dir, &writable) else {
                continue;
            };
            if holds_home(&real) || writable.iter().any(|open| real.starts_with(open)) {
                continue;
            }
            let root = install_root(&real, homes);
            tools.push(real);
            if let Some(root) = root {
                installs.push(root.clone());
                tools.push(root);
            }
        }
        for tool in tools {
            // The link itself, if it is one, and what it leads to
            let real = real_unless_planted(&tool, &writable);
            for path in [Some(tool), real].into_iter().flatten() {
                let twice = first.iter().any(|rule| rule.path == path);
                if needs_rule(&path) && !twice && !holds_home(&path) {
                    first.push(Rule::read_only(path));
                }
            }
        }
        first.extend(caches.iter().map(|dir| Rule::open(dir, true)));
        if let Some(home) = home {
            let closed = CLOSED_IN_CACHES.iter().map(|path| home.join(path));
            first.extend(closed.map(|path| Rule::closed(path, Why::Outside)));
            let programs = PROGRAMS_IN_CACHES.iter().map(|path| home.join(path));
            first.extend(programs.map(Rule::read_only));
            installs.extend(INSTALLS_HOME.iter().map(|dir| home.join(dir)));
        }
        installs.extend(INSTALLS.iter().map(PathBuf::from));
        Self {
            first,
            installs,
            roots,
            temps,
            above,
        }
    }
}

/// The folder a tool is installed in: what holds its `bin`
fn install_root(bin: &Path, homes: &[PathBuf]) -> Option<PathBuf> {
    let name = bin.file_name()?.to_str()?;
    let root = bin.parent()?;
    let home = homes.iter().find(|home| root.starts_with(home))?;
    let inside = root.strip_prefix(home).ok()?;
    let too_much = inside.as_os_str().is_empty()
        || NOT_A_TOOL.iter().any(|dir| Path::new(dir) == inside)
        // Somebody's project with a `bin`, not an installed tool
        || root.join(".git").exists();
    (matches!(name, "bin" | "sbin" | "shims") && !too_much).then(|| root.to_path_buf())
}

/// Other files that `~/.gitconfig` names. git stops when it can't read one
fn git_includes(file: &Path, home: &Path, depth: usize) -> Vec<PathBuf> {
    const KEYS: &[&str] = &[
        "path",
        "excludesfile",
        "attributesfile",
        "hookspath",
        "template",
        "allowedsignersfile",
    ];
    let mut found = Vec::new();
    let Ok(text) = std::fs::read_to_string(file) else {
        return found;
    };
    for line in text.lines() {
        // Also `[include] path = x` in one line
        let line = line.rsplit_once(']').map_or(line, |(_, rest)| rest);
        let Some((name, value)) = line.split_once('=') else {
            continue;
        };
        let name = name.trim().to_ascii_lowercase();
        if !KEYS.contains(&name.as_str()) {
            continue;
        }
        let value = value.trim().trim_matches('"');
        let path = match value.strip_prefix("~/") {
            Some(rest) => home.join(rest),
            None => file.parent().unwrap_or(home).join(value),
        };
        let holds_home = home.starts_with(&path);
        if value.is_empty() || holds_home || path.is_dir() && name != "hookspath" {
            continue;
        }
        if name == "path" && depth < 3 {
            found.extend(git_includes(&path, home, depth + 1));
        }
        found.push(path);
    }
    found
}

/// What stays closed whatever is opened: keys and capy's own files. After everything else
pub fn last(facts: &Facts) -> Vec<Rule> {
    let mut rules = Vec::new();
    let mut close = |path: PathBuf, why| {
        let real = real(&path).filter(|real| *real != path);
        for path in [Some(path), real].into_iter().flatten() {
            rules.push(Rule::closed(path, why));
        }
    };
    for home in &facts.homes {
        close(home.join(".ssh"), Why::Keys(Group::Ssh));
        close(home.join(".gnupg"), Why::Keys(Group::Gpg));
        close(home.join("Library/Keychains"), Why::Keys(Group::Keychain));
        close(home.join(".capy"), Why::Capy);
    }
    if let Some(gnupg) = &facts.gnupg {
        close(gnupg.clone(), Why::Keys(Group::Gpg));
    }
    for capy in &facts.capy {
        close(capy.clone(), Why::Capy);
    }
    let skills = |home: &Path| Rule::read_only(home.join("skills"));
    let mut open: Vec<Rule> = facts
        .homes
        .iter()
        .map(|h| skills(&h.join(".capy")))
        .collect();
    if let Some(capy) = facts.capy.first() {
        open.push(skills(capy));
    }
    rules.extend(open);
    rules
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg(target_os = "macos")]
    fn the_system_names_the_same_folders_as_getconf() {
        use nix::libc::{_CS_DARWIN_USER_CACHE_DIR, _CS_DARWIN_USER_TEMP_DIR};

        for (name, id) in [
            ("DARWIN_USER_TEMP_DIR", _CS_DARWIN_USER_TEMP_DIR),
            ("DARWIN_USER_CACHE_DIR", _CS_DARWIN_USER_CACHE_DIR),
        ] {
            let mut getconf = std::process::Command::new("/usr/bin/getconf");
            let output = crate::start::output(getconf.arg(name)).unwrap();
            let printed = PathBuf::from(String::from_utf8(output.stdout).unwrap().trim());
            assert!(printed.is_absolute(), "{name}");
            assert_eq!(system_dir(id), printed.canonicalize().ok(), "{name}");
        }
    }

    #[test]
    fn the_folder_of_a_tool_is_never_a_folder_with_other_things() {
        let homes = [PathBuf::from("/h/me")];
        let root = |bin: &str| install_root(Path::new(bin), &homes);
        assert_eq!(root("/h/me/.volta/bin"), Some("/h/me/.volta".into()));
        let node = "/h/me/Library/x/v24/bin";
        assert_eq!(root(node), Some("/h/me/Library/x/v24".into()));
        for bin in [
            "/h/me/bin",
            "/h/me/.local/bin",
            "/h/me/.cargo/bin",
            "/h/me/.docker/bin",
            "/h/me/Documents/bin",
            "/h/me/x/scripts",
            "/usr/local/bin",
        ] {
            assert_eq!(root(bin), None, "{bin}");
        }
    }

    #[test]
    fn finds_the_files_that_a_gitconfig_names() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let text = "[user]\n\tname = x\n[core]\n\texcludesFile = ~/.ignore\n[include] path = \"more\"\n\
                    [includeIf \"gitdir:~/w/\"]\n\tpath = ~/w/config\n[include]\n\tpath = ~/\n";
        std::fs::write(home.join(".gitconfig"), text).unwrap();
        std::fs::write(home.join("more"), "[commit]\ntemplate = /t\n").unwrap();
        let mut found = git_includes(&home.join(".gitconfig"), home, 0);
        found.sort_unstable();
        let mut expected = [
            PathBuf::from("/t"),
            home.join(".ignore"),
            home.join("more"),
            home.join("w/config"),
        ];
        expected.sort_unstable();
        assert_eq!(found, expected);
    }
}

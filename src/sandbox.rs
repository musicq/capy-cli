//! What commands of the model can reach (docs/design/sandbox.md). So far: not the secrets in the environment. The rules
//! for files are here too, but nothing asks them yet.

pub mod env;
#[allow(dead_code)] // Until commands and file tools ask them
pub mod groups;
#[allow(dead_code)]
pub mod places;
#[allow(dead_code)]
pub mod project;
#[allow(dead_code)]
pub mod rules;
#[allow(dead_code)]
pub mod settings;

use std::path::{Path, PathBuf};

pub use groups::Group;
use project::Project;
use rules::{Why, real};

/// What the rules depend on besides the thread. Taken from the environment once, so tests can make their own
#[allow(dead_code)]
#[derive(Debug, Clone, Default)]
pub struct Facts {
    /// `$HOME`, and the account's home folder if that is another one. Real paths
    pub homes: Vec<PathBuf>,
    /// capy's folder, then the folders of its sockets
    pub capy: Vec<PathBuf>,
    /// `$PATH`
    pub path: Vec<PathBuf>,
    /// `$TMPDIR`
    pub temp: Option<PathBuf>,
    pub gnupg: Option<PathBuf>,
    pub ssh_agent: Option<PathBuf>,
    /// More folders of tools: `$RUSTUP_HOME`, and the user's skills
    pub tools: Vec<PathBuf>,
    /// The variables with the keys that capy itself uses
    pub own_keys: Vec<String>,
}

#[allow(dead_code)]
impl Facts {
    pub fn from_env(capy: &crate::paths::Home, own_keys: Vec<String>) -> Self {
        let var = |name: &str| std::env::var_os(name).filter(|value| !value.is_empty());
        let path = |name: &str| var(name).map(PathBuf::from).filter(|p| p.is_absolute());
        let mut homes = Vec::new();
        for home in [path("HOME"), account_home()].into_iter().flatten() {
            let home = real(&home).unwrap_or(home);
            // Everything is below "/": a user without a home folder
            if home.parent().is_some() && !homes.contains(&home) {
                homes.push(home);
            }
        }
        let mut dirs = vec![capy.root().to_path_buf()];
        dirs.extend(crate::paths::fallback_socket_dirs());
        let dirs = dirs.into_iter().map(|dir| real(&dir).unwrap_or(dir));
        Self {
            homes,
            capy: dirs.collect(),
            path: var("PATH")
                .map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
                .unwrap_or_default()
                .into_iter()
                .filter(|dir| dir.is_absolute())
                .collect(),
            temp: path("TMPDIR"),
            gnupg: path("GNUPGHOME"),
            ssh_agent: path(env::SSH_AGENT),
            tools: path("RUSTUP_HOME").into_iter().collect(),
            own_keys,
        }
    }
}

#[cfg(unix)]
fn account_home() -> Option<PathBuf> {
    let user = nix::unistd::User::from_uid(nix::unistd::getuid()).ok()??;
    Some(user.dir).filter(|dir| dir.is_absolute())
}

#[cfg(not(unix))]
fn account_home() -> Option<PathBuf> {
    None
}

/// The folders that belong to the project
#[allow(dead_code)]
impl Project {
    pub fn dirs(&self) -> impl Iterator<Item = &Path> {
        std::iter::once(self.root.as_path()).chain(self.git.as_deref())
    }
}

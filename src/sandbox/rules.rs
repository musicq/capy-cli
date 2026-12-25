//! Which paths are open: one ordered list, the last rule that fits a path wins. `decide` and the profile for the
//! system's sandbox (macos.rs) are both made from it.

use std::path::{Component, Path, PathBuf};

/// Why a path is closed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    Outside,
    /// ssh and gpg keys, the keychain. Only their programs may use them
    Keys(super::Group),
    /// capy's own folder and its sockets
    Capy,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    pub path: PathBuf,
    /// Not what is below it
    pub only: bool,
    /// None: as the rules before say
    pub read: Option<bool>,
    pub write: Option<bool>,
    pub why: Why,
}

impl Rule {
    pub fn read_only(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            only: false,
            read: Some(true),
            write: Some(false),
            why: Why::Outside,
        }
    }

    pub fn open(path: impl Into<PathBuf>, write: bool) -> Self {
        Self {
            write: write.then_some(true),
            ..Self::read_only(path)
        }
    }

    pub fn closed(path: impl Into<PathBuf>, why: Why) -> Self {
        Self {
            read: Some(false),
            why,
            ..Self::read_only(path)
        }
    }

    fn fits(&self, path: &Path) -> bool {
        match self.read == Some(false) {
            // A name that doesn't exist yet comes as it was written, and most Macs don't tell cases apart
            true => below(path, &self.path, cfg!(target_os = "macos")),
            false if self.only => path == self.path,
            false => path.starts_with(&self.path),
        }
    }
}

/// Whether `path` is `folder` or inside it
fn below(path: &Path, folder: &Path, any_case: bool) -> bool {
    if !any_case {
        return path.starts_with(folder);
    }
    let mut parts = path.components();
    folder.components().all(|part| {
        parts
            .next()
            .is_some_and(|other| other.as_os_str().eq_ignore_ascii_case(part.as_os_str()))
    })
}

/// Whether the real path `path` is open. Without a rule everything can be read and nothing written
pub fn decide(rules: &[Rule], path: &Path, write: bool) -> Result<(), Why> {
    // The same folder, by the name of the volume it is on
    let path = match path.strip_prefix("/System/Volumes/Data") {
        Ok(rest) if cfg!(target_os = "macos") => &Path::new("/").join(rest),
        _ => path,
    };
    let last = |of: fn(&Rule) -> Option<bool>| {
        let mut rules = rules.iter().rev();
        rules.find_map(|rule| {
            let open = of(rule)?;
            rule.fits(path).then_some((open, rule.why))
        })
    };
    let (read, why) = last(|rule| rule.read).unwrap_or((true, Why::Outside));
    if !read {
        return Err(why);
    }
    match last(|rule| rule.write) {
        _ if !write => Ok(()),
        Some((true, _)) => Ok(()),
        Some((false, why)) => Err(why),
        None => Err(Why::Outside),
    }
}

/// Make an absolute path real as far as it exists: links are followed, and what doesn't exist yet is added as it is.
/// None when a link on the way points nowhere
pub fn real(path: &Path) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(_) | Component::RootDir => out.push(component),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => {
                out.push(name);
                if let Ok(real) = out.canonicalize() {
                    out = real;
                } else if out.symlink_metadata().is_ok_and(|meta| meta.is_symlink()) {
                    return None;
                }
            }
        }
    }
    Some(out)
}

/// The same, but None when it goes through a link that a command could have made: one in a folder that is open for
/// writing. Following it at the next start would open what it points at
pub fn real_unless_planted(path: &Path, writable: &[PathBuf]) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    let mut links = 0;
    let mut rest: Vec<PathBuf> = vec![path.to_path_buf()];
    while let Some(part) = rest.pop() {
        let mut parts = part.components();
        let Some(first) = parts.next() else { continue };
        let left = parts.as_path().to_path_buf();
        if !left.as_os_str().is_empty() {
            rest.push(left);
        }
        match first {
            Component::Prefix(_) | Component::RootDir => out = PathBuf::from(first.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => {
                let next = out.join(name);
                match std::fs::read_link(&next) {
                    Ok(target) => {
                        links += 1;
                        let planted = writable.iter().any(|dir| next.starts_with(dir));
                        if planted || links > 40 {
                            return None;
                        }
                        rest.push(target);
                    }
                    Err(_) => out = next,
                }
            }
        }
    }
    // The case and the form of the letters as they are on disk
    Some(out.canonicalize().unwrap_or(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_last_rule_that_fits_wins() {
        let rules = [
            Rule::open("/tmp", true),
            Rule::closed("/home/me", Why::Outside),
            Rule::read_only("/home/me/tools"),
            Rule::open("/home/me/code/p", true),
            Rule::open("/home/me/tools/x", false),
            Rule::closed("/home/me/.capy", Why::Capy),
        ];
        let check =
            |path: &str| [false, true].map(|write| decide(&rules, Path::new(path), write).is_ok());
        assert_eq!(check("/usr/bin/git"), [true, false]);
        assert_eq!(check("/tmp/a"), [true, true]);
        assert_eq!(check("/home/me"), [false, false]);
        assert_eq!(check("/home/me/tools/x/y"), [true, false]);
        assert_eq!(check("/home/me/code/p/f"), [true, true]);
        assert_eq!(check("/home/me/code/pq"), [false, false]);
        let capy = decide(&rules, Path::new("/home/me/.capy/x"), false);
        assert_eq!(capy, Err(Why::Capy));
        if cfg!(target_os = "macos") {
            assert_eq!(check("/home/ME/.Capy/new"), [false, false]);
            assert_eq!(check("/System/Volumes/Data/home/me/f"), [false, false]);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_link_in_a_folder_that_commands_can_write_is_not_followed() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let open = root.join("open");
        for name in ["open", "tool/bin", "private"] {
            std::fs::create_dir_all(root.join(name)).unwrap();
        }
        symlink("../tool", root.join("open/link")).unwrap();
        symlink("tool", root.join("link")).unwrap();
        symlink("open/link", root.join("both")).unwrap();
        let real = |name: &str| real_unless_planted(&root.join(name), std::slice::from_ref(&open));
        assert_eq!(real("link/bin"), Some(root.join("tool/bin")));
        assert_eq!(real("tool/../link/bin"), Some(root.join("tool/bin")));
        assert_eq!(real("missing/x"), Some(root.join("missing/x")));
        assert_eq!(real("open/link/bin"), None);
        assert_eq!(real("both/bin"), None);
        symlink("loop", root.join("loop")).unwrap();
        assert_eq!(real("loop"), None);
    }
}

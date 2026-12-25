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
    /// None: as the rules before say
    pub read: Option<bool>,
    pub write: Option<bool>,
    pub why: Why,
}

impl Rule {
    pub fn read_only(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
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

/// The rules that make a difference, for reading or for writing: each costs time at every start of a command. Opening
/// for reading what isn't there makes none either
#[cfg(any(target_os = "macos", test))]
pub fn needed(rules: &[Rule], write: bool, exists: impl Fn(&Path) -> bool) -> Vec<(bool, &Path)> {
    let mut kept: Vec<(bool, &Path)> = Vec::new();
    for rule in rules {
        let (path, open) = (
            rule.path.as_path(),
            if write { rule.write } else { rule.read },
        );
        let Some(open) = open else { continue };
        if open && rule.write != Some(true) && !exists(path) {
            continue;
        }
        let is_so = |any_case: bool| {
            let above = |(_, dir): &&(bool, &Path)| below(path, dir, any_case);
            kept.iter()
                .rev()
                .find(above)
                .map_or(!write, |(open, _)| *open)
                == open
        };
        let mut others = kept.iter().filter(|(other, _)| *other != open);
        let changes_one = others.any(|(_, other)| below(other, path, true));
        if changes_one || !is_so(false) || !is_so(true) {
            kept.push((open, path));
        }
    }
    kept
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

    /// Made-up lists of rules, and every path there can be in them
    #[test]
    fn leaving_out_what_makes_no_difference_makes_none() {
        let mut seed = 7_u32;
        let mut next = |below: u32| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12_345);
            (seed >> 16) % below
        };
        let mut all = vec![PathBuf::from("/")];
        for depth in 0..4 {
            let last: Vec<PathBuf> = all
                .iter()
                .filter(|p| p.components().count() == depth + 1)
                .cloned()
                .collect();
            all.extend(
                last.iter()
                    .flat_map(|dir| ["a", "b", "c"].map(|name| dir.join(name))),
            );
        }
        let mut left_out = 0;
        for _ in 0..400 {
            let rules: Vec<Rule> = (0..12)
                .map(|_| {
                    let path = &all[next(all.len() as u32) as usize];
                    match next(4) {
                        0 => Rule::open(path, true),
                        1 => Rule::open(path, false),
                        2 => Rule::read_only(path),
                        _ => Rule::closed(path, Why::Outside),
                    }
                })
                .collect();
            for write in [false, true] {
                let needed = needed(&rules, write, |_| true);
                left_out += rules.len() - needed.len();
                for path in &all {
                    let of = |rule: &Rule| if write { rule.write } else { rule.read };
                    let fits = |rule: &&Rule| of(rule).is_some() && path.starts_with(&rule.path);
                    let before = rules.iter().rfind(fits).and_then(of).unwrap_or(!write);
                    let after = needed.iter().rfind(|(_, dir)| path.starts_with(dir));
                    let after = after.map_or(!write, |(open, _)| *open);
                    assert_eq!(before, after, "{path:?} {write} {rules:#?} {needed:?}");
                }
            }
        }
        assert!(left_out > 1000, "{left_out}");
        // What isn't there only loses that it can be read
        let rules = [
            Rule::closed("/a", Why::Outside),
            Rule::open("/a/b", false),
            Rule::open("/a/c", true),
        ];
        let needed = needed(&rules, false, |_| false);
        assert_eq!(
            needed,
            [(false, Path::new("/a")), (true, Path::new("/a/c"))]
        );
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

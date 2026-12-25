//! What the project is: the folders a thread's commands and file tools may change (docs/design/sandbox.md, section 3).
//!
//! The file `.git` of a worktree is the project's own and could point anywhere, so the repository it names is only
//! opened when that repository names this worktree too.

use std::fs;
use std::path::{Component, Path, PathBuf};

/// The thread's project. All paths are real ones
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Project {
    pub root: PathBuf,
    /// The repository's folder outside the root, for a worktree or a submodule
    pub git: Option<PathBuf>,
    /// The main repository: what is opened for a project counts in all its worktrees
    pub key: PathBuf,
}

/// None: capy was started in the home folder or above it. `cwd` and `homes` are real paths
pub fn find(cwd: &Path, homes: &[PathBuf]) -> Option<Project> {
    let holds_home = |dir: &Path| homes.iter().any(|home| home.starts_with(dir));
    if holds_home(cwd) {
        return None;
    }
    let plain = |root: &Path| Project {
        root: root.to_path_buf(),
        git: None,
        key: root.to_path_buf(),
    };
    let Some(root) = cwd.ancestors().find(|dir| is_mine(&dir.join(".git"))) else {
        return Some(plain(cwd));
    };
    // Dotfiles: the repository is the home folder
    if holds_home(root) {
        return Some(plain(cwd));
    }
    let Some((git, key)) = linked(root) else {
        return Some(plain(root));
    };
    Some(Project {
        root: root.to_path_buf(),
        git: (!git.starts_with(root)).then_some(git),
        key,
    })
}

/// There, and not somebody else's: `/tmp/.git` of another user would make `/tmp` the project
fn is_mine(git: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        fs::symlink_metadata(git).is_ok_and(|meta| meta.uid() == crate::paths::effective_uid())
    }
    #[cfg(not(unix))]
    {
        git.exists()
    }
}

/// The folder that the file `.git` names, and the main repository, if both sides agree
fn linked(root: &Path) -> Option<(PathBuf, PathBuf)> {
    let file = root.join(".git");
    if !fs::symlink_metadata(&file).ok()?.is_file() {
        return None;
    }
    let text = fs::read_to_string(&file).ok()?;
    let named = text.strip_prefix("gitdir:")?.trim();
    let dir = root.join(named).canonicalize().ok()?;
    worktree(&dir, &file).or_else(|| submodule(&dir, root))
}

/// `<repository>/worktrees/<name>`, whose file `gitdir` names `file`
fn worktree(dir: &Path, file: &Path) -> Option<(PathBuf, PathBuf)> {
    let worktrees = dir.parent()?;
    let common = worktrees.parent()?;
    if worktrees.file_name()? != "worktrees" || !is_repository(common) {
        return None;
    }
    let back = fs::read_to_string(dir.join("gitdir")).ok()?;
    if dir.join(back.trim()).canonicalize().ok()? != file.canonicalize().ok()? {
        return None;
    }
    let key = match common.file_name()?.to_str() {
        Some(".git") => common.parent()?,
        // A bare one
        _ => common,
    };
    Some((common.to_path_buf(), key.to_path_buf()))
}

/// `<parent>/.git/modules/<name>`, whose config names `root`
fn submodule(dir: &Path, root: &Path) -> Option<(PathBuf, PathBuf)> {
    let parts: Vec<Component> = dir.components().collect();
    let modules = parts
        .windows(2)
        .any(|pair| pair[0].as_os_str() == ".git" && pair[1].as_os_str() == "modules");
    if !modules || !is_repository(dir) {
        return None;
    }
    let config = fs::read_to_string(dir.join("config")).ok()?;
    let back = config.lines().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim() == "worktree").then(|| value.trim().trim_matches('"'))
    })?;
    (dir.join(back).canonicalize().ok()? == root).then(|| (dir.to_path_buf(), root.to_path_buf()))
}

fn is_repository(dir: &Path) -> bool {
    dir.join("HEAD").is_file() && dir.join("objects").is_dir()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn git(dir: &Path, args: &[&str]) {
        let output = Command::new("git")
            .args(["-c", "user.name=T", "-c", "user.email=t@example.org"])
            .args([
                "-c",
                "protocol.file.allow=always",
                "-c",
                "commit.gpgsign=false",
            ])
            .args(args)
            .current_dir(dir)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .output()
            .unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
    }

    struct Tree(#[allow(dead_code)] tempfile::TempDir, PathBuf);

    /// A home folder with a repository `code/main`
    fn tree() -> Tree {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().canonicalize().unwrap().join("home");
        let main = home.join("code/main");
        fs::create_dir_all(main.join("a/b")).unwrap();
        fs::write(main.join("f"), "x").unwrap();
        git(&main, &["init", "-q"]);
        git(&main, &["add", "f"]);
        git(&main, &["commit", "-qm", "one"]);
        Tree(dir, home)
    }

    #[test]
    fn it_is_the_repository_or_the_folder() {
        let Tree(_dir, home) = &tree();
        let homes = [home.clone()];
        let main = home.join("code/main");
        let expected = Project {
            root: main.clone(),
            git: None,
            key: main.clone(),
        };
        assert_eq!(find(&main, &homes), Some(expected.clone()));
        assert_eq!(find(&main.join("a/b"), &homes), Some(expected));
        let plain = home.join("notes");
        fs::create_dir(&plain).unwrap();
        assert_eq!(find(&plain, &homes).unwrap().root, plain);
        // Nothing is the project of the home folder and what is above it
        for dir in [home.as_path(), home.parent().unwrap(), Path::new("/")] {
            assert_eq!(find(dir, &homes), None);
        }
    }

    #[test]
    fn a_repository_that_is_the_home_folder_opens_only_the_folder() {
        let Tree(_dir, home) = &tree();
        git(home, &["init", "-q"]);
        let dir = home.join(".config/thing");
        fs::create_dir_all(&dir).unwrap();
        let project = find(&dir, std::slice::from_ref(home)).unwrap();
        assert_eq!(project.root, dir);
    }

    #[test]
    fn a_worktree_opens_the_repository_that_knows_it() {
        let Tree(_dir, home) = &tree();
        let main = home.join("code/main");
        let tree = home.join("code/tree");
        git(&main, &["worktree", "add", "-q", tree.to_str().unwrap()]);
        let project = find(&tree, std::slice::from_ref(home)).unwrap();
        assert_eq!(project.root, tree);
        assert_eq!(project.git, Some(main.join(".git")));
        assert_eq!(project.key, main);

        // Another folder that claims to be this worktree
        let forged = home.join("code/forged");
        fs::create_dir(&forged).unwrap();
        fs::copy(tree.join(".git"), forged.join(".git")).unwrap();
        let project = find(&forged, std::slice::from_ref(home)).unwrap();
        assert_eq!((project.git, project.key), (None, forged.clone()));

        // One that brings the folder it names along, which points at the repository
        let own = forged.join("g/worktrees/x");
        fs::create_dir_all(&own).unwrap();
        fs::write(own.join("gitdir"), forged.join(".git").to_str().unwrap()).unwrap();
        fs::write(own.join("commondir"), main.join(".git").to_str().unwrap()).unwrap();
        fs::write(forged.join(".git"), "gitdir: g/worktrees/x\n").unwrap();
        assert_eq!(find(&forged, std::slice::from_ref(home)).unwrap().git, None);
        // Its folder of worktrees is a link into the repository
        fs::write(
            forged.join(".git"),
            format!("gitdir: {}\n", main.join(".git").display()),
        )
        .unwrap();
        assert_eq!(find(&forged, std::slice::from_ref(home)).unwrap().git, None);
    }

    #[test]
    fn a_submodule_opens_its_own_part() {
        let Tree(_dir, home) = &tree();
        let main = home.join("code/main");
        let other = home.join("code/other");
        fs::create_dir(&other).unwrap();
        git(&other, &["init", "-q"]);
        let add = ["submodule", "--quiet", "add", main.to_str().unwrap(), "sub"];
        git(&other, &add);
        let project = find(&other.join("sub"), std::slice::from_ref(home)).unwrap();
        assert_eq!(project.root, other.join("sub"));
        assert_eq!(project.git, Some(other.join(".git/modules/sub")));
    }
}

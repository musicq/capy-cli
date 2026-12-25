use std::os::unix::fs::symlink;

use super::*;

struct Place {
    _dir: tempfile::TempDir,
    root: PathBuf,
}

impl Place {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        Self { _dir: dir, root }
    }

    fn write(&self, name: &str, text: &str) -> PathBuf {
        let path = self.root.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        path
    }

    /// Every name in the folder, so that nothing of capy's is left there
    fn names(&self) -> Vec<String> {
        let entries = fs::read_dir(&self.root).unwrap();
        let mut names: Vec<String> = entries
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }
}

fn text(text: &str) -> State {
    State::File {
        id: blob_id(text.as_bytes()),
        x: false,
    }
}

fn put_text(path: &Path, from: Option<&str>, to: Option<&str>) -> Result<Option<u32>, Why> {
    let from = from.map(text);
    let state = to.map(text);
    let target = state.as_ref().map(|state| Target {
        state,
        content: to.unwrap_or_default().as_bytes(),
        mode: Some(0o600),
    });
    put(path, from.as_ref(), target.as_ref())
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn a_file_goes_back_with_its_rights_or_not_at_all() {
    let place = Place::new();
    let file = place.write("a", "new");
    fs::set_permissions(&file, Permissions::from_mode(0o640)).unwrap();
    assert_eq!(put_text(&file, Some("new"), Some("old")), Ok(Some(0o640)));
    assert_eq!(fs::read_to_string(&file).unwrap(), "old");
    assert_eq!(mode(&file), 0o640);
    // Somebody saved it meanwhile
    fs::write(&file, "mine").unwrap();
    assert_eq!(put_text(&file, Some("old"), Some("new")), Err(Why::Changed));
    assert_eq!(put_text(&file, Some("old"), None), Err(Why::Changed));
    assert_eq!(put_text(&file, None, Some("new")), Err(Why::Changed));
    assert_eq!(fs::read_to_string(&file).unwrap(), "mine");
    assert_eq!(put_text(&file, Some("mine"), None), Ok(Some(0o640)));
    assert!(!file.exists());
    // One that is made again gets the rights it had
    assert_eq!(put_text(&file, None, Some("back")), Ok(None));
    assert_eq!(mode(&file), 0o600);
    assert_eq!(place.names(), ["a"]);
}

#[test]
fn the_x_bit_and_links_come_back() {
    let place = Place::new();
    let file = place.write("run", "x");
    fs::set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
    let with_x = State::File {
        id: blob_id(b"x"),
        x: true,
    };
    let to = Target {
        state: &with_x,
        content: b"x",
        mode: None,
    };
    put(&file, Some(&text("x")), Some(&to)).unwrap();
    assert_eq!(mode(&file), 0o755);
    let link = State::Link {
        id: blob_id(b"nowhere"),
    };
    let to = Target {
        state: &link,
        content: b"nowhere",
        mode: None,
    };
    put(&file, Some(&with_x), Some(&to)).unwrap();
    assert_eq!(fs::read_link(&file).unwrap(), Path::new("nowhere"));
    put(&file, Some(&link), None).unwrap();
    assert_eq!(place.names(), [""; 0]);
}

/// The other one saves between the look and the change. Then this is what capy finds in its own file
#[test]
fn a_file_saved_in_the_same_moment_is_given_back() {
    let place = Place::new();
    let file = place.write("a", "saved just now");
    let old = text("old");
    let to = text("back");
    let target = Target {
        state: &to,
        content: b"back",
        mode: None,
    };
    let folder = Folder::open(&place.root).unwrap().unwrap();
    let name = OsStr::new("a");
    let temp = || Temp::write(&folder, &place.root, &target, None).unwrap();
    assert_eq!(temp().change_places(name, &old), Err(Why::Changed));
    assert_eq!(fs::read_to_string(&file).unwrap(), "saved just now");
    let removed = remove(&folder, name, &old, &place.root);
    assert_eq!(removed, Err(Why::Changed));
    assert_eq!(fs::read_to_string(&file).unwrap(), "saved just now");
    assert_eq!(temp().take_free_place(name), Err(Why::InTheWay));
    assert_eq!(place.names(), ["a"]);
}

/// A command that still runs can put a link in the place of a folder at any moment
#[test]
fn a_link_in_the_same_moment_leads_nowhere() {
    let place = Place::new();
    place.write("dir/a", "old");
    let closed = place.write("closed/b", "secret");
    let dir = place.root.join("dir");
    let folder = Folder::open(&dir).unwrap().unwrap();
    fs::rename(&dir, place.root.join("moved")).unwrap();
    symlink("closed", &dir).unwrap();
    let to = text("back");
    let target = Target {
        state: &to,
        content: b"back",
        mode: None,
    };
    let temp = Temp::write(&folder, &dir, &target, None).unwrap();
    temp.take_free_place(OsStr::new("new")).unwrap();
    remove(&folder, OsStr::new("a"), &text("old"), &dir).unwrap();
    let closed = closed.parent().unwrap();
    assert_eq!(fs::read_dir(closed).unwrap().count(), 1);
    assert!(place.root.join("moved/new").exists() && !place.root.join("moved/a").exists());
    assert!(matches!(
        Folder::make(&dir.join("deeper")),
        Err(Why::InTheWay)
    ));
}

#[test]
fn nothing_is_written_through_a_link_or_over_a_folder() {
    let place = Place::new();
    let other = place.write("other/a", "yours");
    symlink(place.root.join("other"), place.root.join("dir")).unwrap();
    let through = place.root.join("dir/a");
    assert_eq!(
        put_text(&through, Some("yours"), Some("x")),
        Err(Why::InTheWay)
    );
    assert_eq!(put_text(&through, Some("yours"), None), Err(Why::InTheWay));
    assert_eq!(fs::read_to_string(&other).unwrap(), "yours");
    // A folder with something in it, and a file where a folder should be
    assert_eq!(
        put_text(&place.root.join("other"), None, Some("x")),
        Err(Why::InTheWay)
    );
    assert_eq!(
        put_text(&other.join("b"), None, Some("x")),
        Err(Why::InTheWay)
    );
    // An empty one makes room, and missing ones are made
    fs::create_dir_all(place.root.join("empty/inside")).unwrap();
    put_text(&place.root.join("empty"), None, Some("x")).unwrap();
    put_text(&place.root.join("new/one/a"), None, Some("x")).unwrap();
    assert_eq!(place.names(), ["dir", "empty", "new", "other"]);
}

#[test]
fn a_folder_that_cannot_be_written_leaves_the_file() {
    let place = Place::new();
    let file = place.write("dir/a", "new");
    let dir = place.root.join("dir");
    fs::set_permissions(&dir, Permissions::from_mode(0o555)).unwrap();
    // Root may write everywhere
    let may = fs::write(dir.join("probe"), "").is_ok();
    let back = put_text(&file, Some("new"), Some("old"));
    let gone = put_text(&file, Some("new"), None);
    fs::set_permissions(&dir, Permissions::from_mode(0o755)).unwrap();
    if !may {
        let failed = Err(Why::Failed("permission denied".into()));
        assert_eq!((back, gone), (failed.clone(), failed));
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
    }
}

#[test]
fn a_path_is_found_through_links_and_dots() {
    let place = Place::new();
    let real = place.write("real/a", "x");
    symlink("real", place.root.join("dir")).unwrap();
    symlink("dir/a", place.root.join("link")).unwrap();
    symlink("real/not-yet", place.root.join("dangling")).unwrap();
    symlink("loop", place.root.join("loop")).unwrap();
    let found = |name: &str| resolve(&place.root.join(name)).map(|path| path.0);
    assert_eq!(found("link"), Some(real.clone()));
    assert_eq!(found("dir/a"), Some(real.clone()));
    assert_eq!(found("dir/../real/a"), Some(real));
    assert_eq!(found("dangling"), Some(place.root.join("real/not-yet")));
    assert_eq!(found("no/such/../a"), Some(place.root.join("no/a")));
    assert_eq!(found("loop"), None);
}

#[test]
fn after_a_crash_only_what_is_known_is_taken_away() {
    let place = Place::new();
    let file = place.write("a", "x");
    place.write(".capy-undo-1-1", "known");
    place.write(".capy-undo-1-2", "never seen");
    clean(&file, |state| *state == text("known"));
    assert_eq!(place.names(), [".capy-undo-1-2", "a"]);
}

#[test]
fn a_large_file_is_only_known_by_its_size() {
    let place = Place::new();
    let path = place.root.join("large");
    let file = fs::File::create(&path).unwrap();
    file.set_len(MAX_FILE + 1).unwrap();
    let found = look(&path).unwrap();
    assert!(matches!(
        found.state,
        State::Other {
            why: NoCopy::Large,
            ..
        }
    ));
    assert_eq!(state(&path), Some(found.state));
}

#[test]
fn a_file_has_one_name_also_where_case_doesnt_count() {
    let dir = tempfile::tempdir().unwrap();
    let small = dir.path().join("name.rs");
    fs::write(&small, "x").unwrap();
    let large = dir.path().join("NAME.rs");
    // Linux has two files here
    if large.exists() {
        assert_eq!(resolve(&large), resolve(&small));
    }
}

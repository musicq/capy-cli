//! The rules and the handover file. The switch itself needs real processes: tests/daemon/upgrade.rs

use std::os::unix::fs::PermissionsExt;

use super::*;

fn v(text: &str) -> Version {
    Version::parse(text).unwrap()
}

/// A home where capy 0.4.0 runs as a daemon, and an executable per version
fn rule(dir: &Path) -> Rule {
    for version in ["0.3.0", "0.4.0", "0.5.0", "0.6.0"] {
        let versions = dir.join("versions").join(version);
        fs::create_dir_all(&versions).unwrap();
        executable(&versions.join("capy"));
    }
    Rule {
        home: Home::new(dir),
        own: v("0.4.0"),
        floor: v("0.4.0"),
        follow: true,
    }
}

fn executable(path: &Path) {
    fs::write(path, "").unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn exe(dir: &Path, version: &str) -> PathBuf {
    dir.join("versions").join(version).join("capy")
}

fn point_current(dir: &Path, version: &str) {
    let _ = fs::remove_file(dir.join("current"));
    std::os::unix::fs::symlink(format!("versions/{version}"), dir.join("current")).unwrap();
}

fn client(dir: &Path, kind: &str, version: &str) -> ClientInfo {
    ClientInfo {
        kind: kind.into(),
        version: version.into(),
        exe: Some(exe(dir, version).display().to_string()),
    }
}

/// The version wanted, with somebody attached or not
fn wanted(upgrades: &Upgrades, attended: bool) -> Option<String> {
    let wishes = upgrades.0.wishes.borrow();
    let target = upgrades.0.rule.wanted(&wishes, attended, |_| false)?;
    Some(target.name())
}

#[test]
fn the_newest_client_is_followed_and_current_only_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let upgrades = Upgrades::new(rule(d));
    assert_eq!(wanted(&upgrades, false), None);
    let same = upgrades.arrived(&client(d, "tui", "0.4.0"));
    let old = upgrades.arrived(&client(d, "tui", "0.3.0"));
    assert_eq!(wanted(&upgrades, true), None);
    let newer = upgrades.arrived(&client(d, "tui", "0.5.0"));
    assert_eq!(wanted(&upgrades, true).unwrap(), "0.5.0");
    let newest = upgrades.arrived(&client(d, "print", "0.6.0"));
    assert_eq!(wanted(&upgrades, true).unwrap(), "0.6.0");
    // They count as long as they are there
    drop(newest);
    assert_eq!(upgrades.pending().unwrap(), "0.5.0");
    drop(newer);
    point_current(d, "0.6.0");
    assert_eq!(wanted(&upgrades, true), None);
    drop((same, old));
    assert_eq!(wanted(&upgrades, true), None);
    assert_eq!(wanted(&upgrades, false).unwrap(), "0.6.0");
    // An older `current` is a rollback, which tells the daemons itself
    point_current(d, "0.3.0");
    assert_eq!(wanted(&upgrades, false), None);
    // A request goes before everything
    let _newest = upgrades.arrived(&client(d, "tui", "0.6.0"));
    let old = exe(d, "0.3.0");
    upgrades.request(old.to_str().unwrap(), true).unwrap();
    let old = old.canonicalize().unwrap().display().to_string();
    assert_eq!(wanted(&upgrades, true).unwrap(), old);
}

#[test]
fn versions_that_were_left_or_cannot_be_trusted_are_not_followed() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let rule = rule(d);
    let target = |rule: &Rule, version: &str| rule.target(&client(d, "tui", version));
    assert!(target(&rule, "0.5.0").is_some());
    // Switched back from 0.5.0 on request
    let back = Rule {
        floor: v("0.5.0"),
        ..rule.clone()
    };
    assert!(target(&back, "0.5.0").is_none() && target(&back, "0.6.0").is_some());
    let told_only = Rule {
        follow: false,
        ..rule.clone()
    };
    assert!(target(&told_only, "0.6.0").is_none());
    // `capy update --rollback`, and a version that doesn't work
    let state = serde_json::json!({"skip": ["0.5.0"], "bad": ["0.6.0"]});
    fs::write(d.join("update.json"), state.to_string()).unwrap();
    assert!(target(&rule, "0.5.0").is_none() && target(&rule, "0.6.0").is_none());
    fs::remove_file(d.join("update.json")).unwrap();

    let mut nameless = client(d, "tui", "0.5.0");
    nameless.exe = None;
    assert!(rule.target(&nameless).is_none());
    assert!(target(&rule, "a.b.c").is_none());
    let mode = |mode| fs::set_permissions(exe(d, "0.5.0"), fs::Permissions::from_mode(mode));
    mode(0o757).unwrap();
    assert!(target(&rule, "0.5.0").is_none());
    mode(0o644).unwrap();
    assert!(target(&rule, "0.5.0").is_none());
}

#[test]
fn a_client_this_daemon_cannot_talk_to_is_remembered() {
    let dir = tempfile::tempdir().unwrap();
    let d = dir.path();
    let upgrades = Upgrades::new(rule(d));
    assert!(!upgrades.refused(&client(d, "tui", "0.3.0")));
    assert!(upgrades.refused(&client(d, "tui", "0.6.0")));
    assert!(upgrades.refused(&client(d, "tui", "0.5.0")));
    assert_eq!(wanted(&upgrades, true).unwrap(), "0.6.0");
}

#[test]
fn the_preflight_answer_decides() {
    let dir = tempfile::tempdir().unwrap();
    let rule = rule(dir.path());
    let followed = rule.target(&client(dir.path(), "tui", "0.5.0")).unwrap();
    let asked = Target {
        asked: true,
        version: None,
        ..followed.clone()
    };
    let told_back = Target {
        allow_downgrade: true,
        ..asked.clone()
    };
    let answer = |version: &str| Preflight {
        version: version.into(),
        ..Preflight::this()
    };
    assert_eq!(judge(&rule, &followed, &answer("0.5.0")), Ok(v("0.5.0")));
    // The file was replaced by a later version meanwhile
    assert_eq!(judge(&rule, &followed, &answer("0.6.0")), Ok(v("0.6.0")));
    assert!(judge(&rule, &followed, &answer("0.4.0")).is_err());
    assert_eq!(judge(&rule, &asked, &answer("0.4.0")), Ok(v("0.4.0")));
    assert!(judge(&rule, &asked, &answer("0.3.0")).is_err());
    assert_eq!(judge(&rule, &told_back, &answer("0.3.0")), Ok(v("0.3.0")));
    let mut later = answer("0.5.0");
    later.handover = vec![1, 2];
    later.journal = vec![1, 2];
    assert!(judge(&rule, &followed, &later).is_ok());
    later.handover = vec![2];
    assert!(judge(&rule, &followed, &later).is_err());
}

fn handover(thread: ThreadId) -> Handover {
    Handover {
        format: 1,
        thread,
        from_version: "0.0.1".into(),
        floor: Some("0.5.0".into()),
        clients: 2,
        linger_deadline_ms: Some(now_ms() + 60_000),
        carry: Carry {
            model: Some("a/b".into()),
            efforts: [("a/b".to_string(), "high".to_string())].into(),
            last_approval: 7,
            sandbox: Some(false),
            open: Vec::new(),
            news: vec!["The user opened ~/x.".into()],
            announce: None,
        },
    }
}

#[test]
fn the_handover_goes_through_a_private_file_without_a_name() {
    let dir = tempfile::tempdir().unwrap();
    let home = Home::new(dir.path());
    fs::create_dir(home.run_dir()).unwrap();
    let id = ThreadId::new();
    let file = handover(id).write(&home).unwrap();
    let meta = file.metadata().unwrap();
    assert_eq!((meta.mode() & 0o777, meta.nlink()), (0o600, 0));
    assert_eq!(fs::read_dir(home.run_dir()).unwrap().count(), 0);

    let resumed = Inherited::read(Some(file), id);
    assert!(resumed.adopted);
    assert_eq!(resumed.floor, Some(v("0.5.0")));
    let since = resumed.lingering_since(Duration::from_secs(600)).unwrap();
    let idle = since.elapsed().as_secs();
    assert!((535..=545).contains(&idle), "{idle}");
    let carry = resumed.carry.unwrap();
    assert_eq!(carry.last_approval, 7);
    let announce = carry.announce.unwrap();
    assert_eq!(announce.clients, 2);
    assert!(announce.text.contains("updated to"), "{}", announce.text);
}

#[test]
fn a_handover_is_read_tolerantly_or_not_at_all() {
    let id = ThreadId::new();
    let read = |text: String| {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(text.as_bytes()).unwrap();
        file.rewind().unwrap();
        Inherited::read(Some(file), id)
    };
    // The least there can be, and more than this version knows
    let resumed = read(
        serde_json::json!({"format": 1, "thread": id, "from_version": "9.9.9", "mcp": [{"pid": 1}]})
            .to_string(),
    );
    let carry = resumed.carry.unwrap();
    assert_eq!((carry.model, carry.announce), (None, None));
    assert_eq!((resumed.floor, resumed.linger_deadline_ms), (None, None));
    // Cold: still adopted, but nothing to go by
    let other =
        serde_json::json!({"format": 1, "thread": ThreadId::new(), "from_version": "1.0.0"});
    let format = serde_json::json!({"format": 2, "thread": 5});
    for text in [
        "".into(),
        "{oops".into(),
        other.to_string(),
        format.to_string(),
    ] {
        let resumed = read(text);
        assert!(resumed.adopted && resumed.carry.is_none());
    }
    assert!(Inherited::read(None, id).adopted);
}

#[test]
fn only_open_descriptors_are_taken_and_children_do_not_get_them() {
    use std::os::fd::IntoRawFd;
    assert!(inherit(1, "--x").is_err());
    assert!(
        inherit(1_000_000, "--x")
            .unwrap_err()
            .contains("--x 1000000")
    );
    let file = tempfile::tempfile().unwrap();
    inheritable(&[file.as_fd()], true).unwrap();
    let taken = inherit(file.into_raw_fd(), "--x").unwrap();
    let flags = rustix::io::fcntl_getfd(&taken).unwrap();
    assert!(flags.contains(FdFlags::CLOEXEC));
}

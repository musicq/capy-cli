//! Daemons that can't start or can't be talked to yet. (Real ones are in tests/daemon.rs and tests/thin_client.rs.)

use std::os::unix::fs::PermissionsExt;

use tokio::io::AsyncWriteExt;

use super::*;
use crate::proto::{self, DaemonInfo, FrameReader, FromDaemon, Incompatible, PROTOCOL, Welcome};
use crate::session::{Attach, Config, Session};

/// A home directly under /tmp: a socket path has to be short
fn store() -> (tempfile::TempDir, ThreadStore) {
    let dir = tempfile::Builder::new()
        .prefix("cs")
        .tempdir_in("/tmp")
        .unwrap();
    let root = dir.path().canonicalize().unwrap();
    (dir, ThreadStore::new(Home::new(root)))
}

/// capy 0.5.0 as the updater installs it, except that it is this shell script
fn installed(home: &Home, script: &str) -> PathBuf {
    let dir = home.root().join("versions/0.5.0");
    std::fs::create_dir_all(&dir).unwrap();
    let exe = dir.join("capy");
    // While no other test starts something: its process would have the file open for writing too, and Linux starts no
    // such file
    crate::start::alone(|| std::fs::write(&exe, format!("#!/bin/sh\n{script}\n"))).unwrap();
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let _ = std::os::unix::fs::symlink("versions/0.5.0", home.current_link());
    exe
}

fn target(exe: PathBuf) -> Target {
    Target {
        exe,
        ..Target::new_thread().unwrap()
    }
}

#[tokio::test]
async fn a_version_whose_daemon_dies_twice_is_bad() {
    let (_dir, store) = store();
    let root = store.home().root().to_path_buf();
    let runs = root.join("runs");
    let exe = installed(
        store.home(),
        &format!("echo run >> {}\nkill -9 $$", runs.display()),
    );
    let version = Version::new(0, 5, 0);
    let error = open(&store, &target(exe), &Hello::tui(), Outdated::Refuse).await;
    let Err(OpenError::NoDaemon(problem)) = error else {
        panic!("it can't have opened");
    };
    assert!(problem.contains("capy 0.5.0 doesn't start"), "{problem}");
    assert!(problem.contains("capy update --rollback"), "{problem}");
    assert_eq!(std::fs::read_to_string(&runs).unwrap(), "run\nrun\n");
    assert!(update::is_avoided(&root, &version));
    // Once it does run, that's forgotten
    update::started(&root, &version);
    assert!(!update::is_avoided(&root, &version) && update::way_back(&root).is_none());
}

#[tokio::test]
async fn a_daemon_that_says_why_it_cannot_start_is_not_a_bad_version() {
    let (_dir, store) = store();
    let exe = installed(store.home(), "echo 'the journal is damaged'; exit 1");
    let error = open(&store, &target(exe), &Hello::tui(), Outdated::Refuse).await;
    let problem = OpenError::NoDaemon("the journal is damaged".into());
    assert_eq!(error.err(), Some(problem));
    assert!(!store.home().root().join("update.json").exists());
}

#[tokio::test]
async fn a_slow_daemon_is_not_taken_for_a_capy_that_has_the_thread() {
    let (_dir, store) = store();
    let started = store.home().root().join("started");
    // Longer than NO_DAEMON with the lock and without a run file. This test has the lock in its place
    let script = format!(
        "touch {}\nsleep 1.5\necho 'the disk is full'\nexit 1",
        started.display()
    );
    let target = target(installed(store.home(), &script));
    let hello = Hello::tui();
    let lock = async {
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        store.lock(target.id).unwrap()
    };
    let (opened, _lock) = tokio::join!(open(&store, &target, &hello, Outdated::Refuse), lock);
    let problem = OpenError::Refused("the disk is full".into());
    assert_eq!(opened.err(), Some(problem));
}

#[tokio::test]
async fn a_client_is_told_when_its_daemon_is_ready() {
    let (_dir, store) = store();
    let stay = store.home().root().join("stay");
    std::fs::write(&stay, "").unwrap();
    let script = format!(
        "exec >/dev/null\nwhile [ -e {} ]; do sleep 0.05; done",
        stay.display()
    );
    let target = target(installed(store.home(), &script));
    let mut child = Child::start(store.home(), &target).unwrap();
    // It would wait for ever if only its end counted
    child.quiet.notified().await;
    assert!(child.exited().is_none());
    std::fs::remove_file(&stay).unwrap();
}

#[tokio::test]
async fn a_client_waits_for_an_outdated_daemon_that_will_switch() {
    let (_dir, store) = store();
    let target = target("/nowhere/capy".into());
    let _lock = store.lock(target.id).unwrap();
    let socket = store.home().socket_path(target.id).unwrap();
    let listener = tokio::net::UnixListener::bind(&socket).unwrap();
    // A daemon that knows no version of this client twice, and has become a new one the third time
    let daemon = tokio::spawn(async move {
        let session = Session::spawn(
            Config::new(
                &crate::llm::REGISTRY,
                crate::prompt::SessionPrompt::capture().unwrap(),
                crate::skills::SkillCatalog::default(),
            ),
            &tokio::runtime::Handle::current(),
        );
        for n in 0..3 {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            let mut frames = FrameReader::new(read, proto::MAX_INBOUND);
            frames.next().await.unwrap().unwrap();
            if n < 2 {
                let refusal = Incompatible::new(PROTOCOL, PROTOCOL, true, true);
                let line = proto::encode(&FromDaemon::Incompatible(refusal));
                write.write_all(&line).await.unwrap();
                continue;
            }
            let attached = session.attach(Attach {
                resume_after: None,
                replay: false,
                approvals: false,
                queue: 8,
            });
            let attached = attached.await.unwrap();
            let welcome = FromDaemon::Welcome(Box::new(Welcome {
                protocol: PROTOCOL.max,
                daemon: DaemonInfo::this(),
                capabilities: Vec::new(),
                thread: attached.snapshot.clone(),
            }));
            write.write_all(&proto::encode(&welcome)).await.unwrap();
            let synced = crate::session::Envelope {
                seq: None,
                event: attached.synced.clone(),
            };
            write.write_all(&proto::encode(&synced)).await.unwrap();
        }
    });
    // Whoever can't show that it waits is told at once
    let refused = open(&store, &target, &Hello::tui(), Outdated::Refuse).await;
    let Err(OpenError::Refused(problem)) = refused else {
        panic!("it can't have opened");
    };
    assert!(problem.contains("switches when its turn ends"), "{problem}");
    let opened = open(&store, &target, &Hello::tui(), Outdated::Wait).await;
    assert!(opened.is_ok(), "{:?}", opened.err());
    daemon.await.unwrap();
}

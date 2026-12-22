//! `capy -p` never checks for updates (docs/design/daemon.md, section 6.1), also when it is an install that would
//! check in the TUI. The release server is a local listener, so nothing touches the network.

use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

#[test]
fn print_mode_never_checks() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("capy");
    // Managed: only such an install (and never one in target/) checks in the background
    let version = home.join("versions/0.0.1");
    std::fs::create_dir_all(&version).unwrap();
    let exe = version.join("capy");
    let built = Path::new(env!("CARGO_BIN_EXE_capy"));
    if std::fs::hard_link(built, &exe).is_err() {
        std::fs::copy(built, &exe).unwrap();
    }
    let script = dir.path().join("script.jsonl");
    std::fs::write(&script, r#"{"events":[{"pause_ms":300},{"text":"done"}]}"#).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/releases", listener.local_addr().unwrap());
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = requests.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            // Hanging up is an answer: "no information"
            drop(stream);
        }
    });

    let run = |args: &[&str]| -> Output {
        Command::new(&exe)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", dir.path())
            .env("CAPY_HOME", &home)
            .env("CAPY_UPDATE_URL", &base)
            .env("CAPY_TEST_LLM_SCRIPT", &script)
            .current_dir(dir.path())
            .args(args)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let output = run(&["-p", "hello"]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "done");
    assert_eq!(requests.load(Ordering::SeqCst), 0);
    assert!(!home.join("update.json").exists());
    assert!(!home.join("update.lock").exists());

    // The listener would have noticed: an explicit check does ask it
    let output = run(&["update", "--check"]);
    assert!(!output.status.success(), "{output:?}");
    assert!(requests.load(Ordering::SeqCst) > 0);
}

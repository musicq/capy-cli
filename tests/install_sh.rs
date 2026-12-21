//! install.sh end to end: the real script and the real capy binary, served from a local HTTP server, into a
//! temporary HOME and CAPY_HOME. Checks the layout of section 7.4 of docs/design/daemon.md

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;

use sha2::{Digest, Sha256};

const TARGETS: [&str; 4] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
];

/// The archive's `capy`: a wrapper that runs the real binary. `--install-self` copies the running executable,
/// so the result is the real capy; the archive stays tiny (gzipping a debug build takes minutes unoptimized)
fn wrapper() -> Vec<u8> {
    format!("#!/bin/sh\nexec '{}' \"$@\"\n", env!("CARGO_BIN_EXE_capy")).into_bytes()
}

/// dist's archive: `capy-cli-<target>/capy`, plus `<archive>.sha256` with `<hash>  <name>`
fn release_files(binary: &[u8], tag: &str) -> HashMap<String, Vec<u8>> {
    let mut files = HashMap::new();
    for target in TARGETS {
        let mut tar = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_size(binary.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        tar.append_data(&mut header, format!("capy-cli-{target}/capy"), binary)
            .unwrap();
        let archive = tar.into_inner().unwrap().finish().unwrap();
        let name = format!("capy-cli-{target}.tar.gz");
        let hash: String = Sha256::digest(&archive)
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        for dir in ["latest/download".to_string(), format!("download/{tag}")] {
            files.insert(
                format!("/releases/{dir}/{name}.sha256"),
                format!("{hash}  {name}\n").into_bytes(),
            );
            files.insert(format!("/releases/{dir}/{name}"), archive.clone());
        }
    }
    files
}

fn serve(files: HashMap<String, Vec<u8>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/releases", listener.local_addr().unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            if reader.read_line(&mut request).is_err() {
                continue;
            }
            let mut line = String::new();
            while reader.read_line(&mut line).is_ok_and(|n| n > 2) {
                line.clear();
            }
            let path = request.split_whitespace().nth(1).unwrap_or("/");
            let mut stream = stream;
            match files.get(path) {
                Some(body) => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(head.as_bytes());
                    let _ = stream.write_all(body);
                }
                None => {
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                }
            }
        }
    });
    base
}

fn install(base: &str, home: &Path, version: Option<&str>) -> std::process::Output {
    let script = Path::new(env!("CARGO_MANIFEST_DIR")).join("install.sh");
    let mut command = Command::new("sh");
    command
        .arg(script)
        .env("HOME", home)
        .env("CAPY_HOME", home.join(".capy"))
        .env("CAPY_INSTALL_URL", base)
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env_remove("CAPY_VERSION");
    if let Some(version) = version {
        command.env("CAPY_VERSION", version);
    }
    command.output().unwrap()
}

#[test]
fn install_sh_sets_up_versions_current_and_the_link() {
    let binary = wrapper();
    let version = env!("CARGO_PKG_VERSION");
    let base = serve(release_files(&binary, &format!("v{version}")));
    let home = tempfile::tempdir().unwrap();
    let h = home.path();

    let out = install(&base, h, None);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        stdout.contains(&format!("Installed capy {version}")),
        "{stdout}"
    );

    let exe = h.join(".capy/versions").join(version).join("capy");
    assert!(exe.is_file());
    assert_eq!(
        fs::read_link(h.join(".capy/current")).unwrap(),
        Path::new("versions").join(version)
    );
    assert_eq!(
        fs::read_link(h.join(".local/bin/capy")).unwrap(),
        h.join(".capy/current/capy")
    );
    let out = Command::new(h.join(".local/bin/capy"))
        .arg("--version")
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("capy {version}")
    );
    // Nothing temporary left in the versions directory
    let names: Vec<_> = fs::read_dir(h.join(".capy/versions"))
        .unwrap()
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");

    // A second run (or a named version) is harmless
    let out = install(&base, h, Some(&format!("v{version}")));
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(exe.is_file());
}

#[test]
fn install_sh_refuses_a_bad_checksum() {
    let binary = wrapper();
    let mut files = release_files(&binary, "v0.0.0");
    for (path, body) in files.iter_mut() {
        if path.ends_with(".sha256") {
            *body = format!("{}  x\n", "0".repeat(64)).into_bytes();
        }
    }
    let base = serve(files);
    let home = tempfile::tempdir().unwrap();
    let out = install(&base, home.path(), None);
    assert!(
        !out.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("checksum mismatch"));
    assert!(!home.path().join(".capy").exists());
}

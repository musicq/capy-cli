//! Release tooling: builds and signs `latest.json`, the manifest capy's updater trusts (src/update/manifest.rs,
//! section 7.3 of docs/design/daemon.md). Run by the release workflow; see docs/release.md.
//!
//! ```text
//! cargo run --example release_manifest -- keygen DIR
//!     a new password-protected minisign key pair: DIR/capy-release.key and DIR/capy-release.pub
//! cargo run --example release_manifest -- build --tag v0.4.0 --artifacts DIR --out latest.json [--base-url URL] [--published TIME]
//!     one entry per release target, from DIR/capy-cli-<target>.tar.gz (size and SHA-256 computed here,
//!     cross-checked against dist's .sha256 files when present)
//! cargo run --example release_manifest -- sign latest.json
//!     MINISIGN_SECRET_KEY (the .key file's text) and MINISIGN_PASSWORD from the environment; writes
//!     latest.json.minisig and refuses unless the signature verifies against src/update/release.pub
//! cargo run --example release_manifest -- verify latest.json
//!     checks latest.json.minisig against src/update/release.pub, the keys capy is built with
//! ```
//!
//! It lives in examples/ so it can use the `minisign` crate (a dev-dependency) without shipping a signer in capy,
//! and so `cargo test` keeps it compiling. Verification uses `minisign-verify`, the crate capy itself uses

use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

/// The targets of dist-workspace.toml. A release without one of them is refused: clients on that platform
/// would see the release and find nothing to install
const TARGETS: [&str; 4] = [
    "aarch64-apple-darwin",
    "x86_64-apple-darwin",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
];
const DEFAULT_BASE_URL: &str = "https://github.com/musicq/capy-cli/releases";
/// The keys compiled into capy
const RELEASE_KEYS: &str = include_str!("../src/update/release.pub");

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("keygen") => keygen(&args[1..]),
        Some("build") => build(&args[1..]),
        Some("sign") => sign(&args[1..]),
        Some("verify") => verify(&args[1..]),
        _ => Err("usage: release_manifest keygen DIR | build --tag TAG --artifacts DIR --out FILE | sign FILE | verify FILE".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("release_manifest: {e}");
            ExitCode::FAILURE
        }
    }
}

type Result<T> = std::result::Result<T, String>;

fn flag<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .map(String::as_str)
}

fn keygen(args: &[String]) -> Result<()> {
    let dir = PathBuf::from(args.first().ok_or("keygen DIR")?);
    let (sk_path, pk_path) = (dir.join("capy-release.key"), dir.join("capy-release.pub"));
    if sk_path.exists() || pk_path.exists() {
        return Err(format!(
            "{} or {} exists already; not overwriting a key",
            sk_path.display(),
            pk_path.display()
        ));
    }
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    // None: minisign asks for the password twice on the terminal
    let password = std::env::var("MINISIGN_PASSWORD")
        .ok()
        .filter(|p| !p.is_empty());
    let pair =
        minisign::KeyPair::generate_encrypted_keypair(minisign::KeyAlgorithm::Ed25519, password)
            .map_err(|e| e.to_string())?;
    let sk = pair
        .sk
        .to_box(Some("capy release key"))
        .map_err(|e| e.to_string())?
        .to_string();
    let pk = pair.pk.to_box().map_err(|e| e.to_string())?.to_string();
    write_private(&sk_path, sk.as_bytes())?;
    fs::write(&pk_path, pk).map_err(|e| e.to_string())?;
    println!(
        "secret key: {} (password-protected; keep an offline copy)",
        sk_path.display()
    );
    println!("public key: {}", pk_path.display());
    println!(
        "Add this line to src/update/release.pub:\n{}",
        pair.pk.to_base64()
    );
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    file.write_all(bytes).map_err(|e| e.to_string())
}

fn build(args: &[String]) -> Result<()> {
    let tag = flag(args, "--tag").ok_or("build needs --tag")?;
    let artifacts = Path::new(flag(args, "--artifacts").ok_or("build needs --artifacts")?);
    let out = Path::new(flag(args, "--out").ok_or("build needs --out")?);
    let base = flag(args, "--base-url")
        .unwrap_or(DEFAULT_BASE_URL)
        .trim_end_matches('/');
    let manifest = manifest(tag, artifacts, base, flag(args, "--published"))?;
    let text = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())? + "\n";
    fs::write(out, &text).map_err(|e| format!("{}: {e}", out.display()))?;
    println!("{text}");
    Ok(())
}

fn manifest(tag: &str, artifacts: &Path, base: &str, published: Option<&str>) -> Result<Value> {
    let version = tag.strip_prefix('v').unwrap_or(tag);
    semver::Version::parse(version).map_err(|e| format!("tag {tag}: {e}"))?;
    let mut assets = BTreeMap::new();
    for target in TARGETS {
        let name = format!("capy-cli-{target}.tar.gz");
        let path = artifacts.join(&name);
        let bytes = fs::read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let sha256 = hex(&Sha256::digest(&bytes));
        // dist writes `<hash>  <name>` next to each archive; they must agree
        if let Ok(listed) = fs::read_to_string(artifacts.join(format!("{name}.sha256"))) {
            let listed = listed.split_whitespace().next().unwrap_or_default();
            if !listed.eq_ignore_ascii_case(&sha256) {
                return Err(format!(
                    "{name}: dist's checksum {listed} differs from {sha256}"
                ));
            }
        }
        assets.insert(
            target.to_string(),
            json!({"url": format!("{base}/download/{tag}/{name}"), "sha256": sha256, "size": bytes.len()}),
        );
    }
    let mut manifest = json!({
        "schema": 1,
        "version": version,
        "notes": format!("{base}/tag/{tag}"),
        "assets": assets,
    });
    if let Some(published) = published {
        manifest["published"] = json!(published);
    }
    Ok(manifest)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn sign(args: &[String]) -> Result<()> {
    let file = Path::new(args.first().ok_or("sign FILE")?);
    let body = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let sk_text =
        std::env::var("MINISIGN_SECRET_KEY").map_err(|_| "MINISIGN_SECRET_KEY is not set")?;
    let password =
        std::env::var("MINISIGN_PASSWORD").map_err(|_| "MINISIGN_PASSWORD is not set")?;
    let sk_box = minisign::SecretKeyBox::from_string(&sk_text)
        .map_err(|e| format!("MINISIGN_SECRET_KEY: {e}"))?;
    let sk = sk_box
        .into_secret_key(Some(password))
        .map_err(|e| format!("MINISIGN_SECRET_KEY: {e}"))?;
    let signature = sign_with(&body, &sk, &release_keys())?;
    let sig_path = signature_path(file);
    fs::write(&sig_path, signature).map_err(|e| format!("{}: {e}", sig_path.display()))?;
    println!("signed {} → {}", file.display(), sig_path.display());
    Ok(())
}

/// Sign, then check the result the way capy will. A key that isn't in release.pub would publish a release no
/// capy accepts, so that is an error here rather than a silent outage
fn sign_with(
    body: &[u8],
    sk: &minisign::SecretKey,
    trusted: &[minisign_verify::PublicKey],
) -> Result<String> {
    let version = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|m| m["version"].as_str().map(String::from))
        .ok_or("the file is not a release manifest")?;
    let comment = format!("capy {version} latest.json");
    let signature = minisign::sign(
        None,
        sk,
        body,
        Some(&comment),
        Some("signature from the capy release key"),
    )
    .map_err(|e| e.to_string())?
    .to_string();
    check(body, &signature, trusted)?;
    Ok(signature)
}

fn check(body: &[u8], signature: &str, trusted: &[minisign_verify::PublicKey]) -> Result<()> {
    if trusted.is_empty() {
        return Err(
            "src/update/release.pub has no key; capy would refuse this release (docs/release.md)"
                .into(),
        );
    }
    let signature =
        minisign_verify::Signature::decode(signature).map_err(|e| format!("signature: {e}"))?;
    if trusted
        .iter()
        .any(|key| key.verify(body, &signature, false).is_ok())
    {
        Ok(())
    } else {
        Err("the signature doesn't verify with any key in src/update/release.pub".into())
    }
}

fn verify(args: &[String]) -> Result<()> {
    let file = Path::new(args.first().ok_or("verify FILE")?);
    let body = fs::read(file).map_err(|e| format!("{}: {e}", file.display()))?;
    let mut signature = String::new();
    fs::File::open(signature_path(file))
        .and_then(|mut f| f.read_to_string(&mut signature))
        .map_err(|e| format!("{}: {e}", signature_path(file).display()))?;
    check(&body, &signature, &release_keys())?;
    println!("{} is signed by a capy release key", file.display());
    Ok(())
}

fn signature_path(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".minisig");
    PathBuf::from(name)
}

/// The same reading as src/update/keys.rs
fn release_keys() -> Vec<minisign_verify::PublicKey> {
    RELEASE_KEYS
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#') && !l.starts_with("untrusted comment:"))
        .filter_map(|l| minisign_verify::PublicKey::from_base64(l).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn artifacts() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for target in TARGETS {
            let name = format!("capy-cli-{target}.tar.gz");
            let body = format!("archive for {target}");
            fs::write(dir.path().join(&name), &body).unwrap();
            let hash = hex(&Sha256::digest(body.as_bytes()));
            fs::write(
                dir.path().join(format!("{name}.sha256")),
                format!("{hash}  {name}\n"),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn builds_the_manifest_capy_reads() {
        let dir = artifacts();
        let m = manifest(
            "v0.4.0",
            dir.path(),
            DEFAULT_BASE_URL,
            Some("2026-12-20T10:00:00Z"),
        )
        .unwrap();
        assert_eq!(m["schema"], 1);
        assert_eq!(m["version"], "0.4.0");
        assert_eq!(m["published"], "2026-12-20T10:00:00Z");
        assert_eq!(
            m["notes"],
            "https://github.com/musicq/capy-cli/releases/tag/v0.4.0"
        );
        let asset = &m["assets"]["aarch64-apple-darwin"];
        assert_eq!(
            asset["url"],
            "https://github.com/musicq/capy-cli/releases/download/v0.4.0/capy-cli-aarch64-apple-darwin.tar.gz"
        );
        assert_eq!(asset["size"], "archive for aarch64-apple-darwin".len());
        assert_eq!(asset["sha256"].as_str().unwrap().len(), 64);
        assert_eq!(m["assets"].as_object().unwrap().len(), 4);
    }

    #[test]
    fn missing_targets_and_checksum_mismatches_fail() {
        let dir = artifacts();
        fs::write(
            dir.path().join("capy-cli-x86_64-apple-darwin.tar.gz"),
            "changed",
        )
        .unwrap();
        assert!(
            manifest("v0.4.0", dir.path(), DEFAULT_BASE_URL, None)
                .unwrap_err()
                .contains("differs")
        );
        fs::remove_file(dir.path().join("capy-cli-x86_64-apple-darwin.tar.gz")).unwrap();
        assert!(manifest("v0.4.0", dir.path(), DEFAULT_BASE_URL, None).is_err());
        assert!(manifest("latest", artifacts().path(), DEFAULT_BASE_URL, None).is_err());
    }

    #[test]
    fn signing_checks_against_the_trusted_keys() {
        let pair = minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
            .unwrap();
        let public = minisign_verify::PublicKey::from_base64(&pair.pk.to_base64()).unwrap();
        let body = br#"{"schema":1,"version":"0.4.0","assets":{}}"#;
        let signature = sign_with(body, &pair.sk, std::slice::from_ref(&public)).unwrap();
        assert!(signature.contains("trusted comment: capy 0.4.0 latest.json"));
        check(body, &signature, &[public]).unwrap();

        let other =
            minisign::KeyPair::generate_unencrypted_keypair(minisign::KeyAlgorithm::Ed25519)
                .unwrap();
        let other = minisign_verify::PublicKey::from_base64(&other.pk.to_base64()).unwrap();
        assert!(
            sign_with(body, &pair.sk, &[other])
                .unwrap_err()
                .contains("doesn't verify")
        );
        assert!(
            sign_with(body, &pair.sk, &[])
                .unwrap_err()
                .contains("no key")
        );
        assert!(sign_with(b"junk", &pair.sk, &[]).is_err());
    }

    #[test]
    fn an_encrypted_key_box_round_trips() {
        // What the release environment holds: the .key text and its password
        let pair = minisign::KeyPair::generate_encrypted_keypair(
            minisign::KeyAlgorithm::Ed25519,
            Some("pw".into()),
        )
        .unwrap();
        let text = pair.sk.to_box(None).unwrap().to_string();
        let sk = minisign::SecretKeyBox::from_string(&text)
            .unwrap()
            .into_secret_key(Some("pw".into()))
            .unwrap();
        let public = minisign_verify::PublicKey::from_base64(&pair.pk.to_base64()).unwrap();
        let body = br#"{"version":"1.0.0"}"#;
        check(
            body,
            &sign_with(body, &sk, std::slice::from_ref(&public)).unwrap(),
            &[public],
        )
        .unwrap();
        let wrong = minisign::SecretKeyBox::from_string(&text)
            .unwrap()
            .into_secret_key(Some("nope".into()));
        assert!(wrong.is_err());
    }
}

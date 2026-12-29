//! The install layout (section 7.4 of docs/design/daemon.md):
//!
//! ```text
//! ~/.capy/versions/.tmp-<random>/capy   download, check size and hash, unpack, run `--version`
//! ~/.capy/versions/0.4.0/capy           rename: atomic, and never over a file in use
//! ~/.capy/current -> versions/0.4.0     a new symlink renamed over the old one: atomic flip
//! ~/.local/bin/capy -> ~/.capy/current/capy
//! ```
//!
//! A version directory is never written after its rename, so a process running 0.3.2 keeps executing
//! `versions/0.3.2/capy` for as long as it lives (on macOS, writing a running binary would also get it killed).
//! Everything that changes the layout holds `update.lock`

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use semver::Version;
use sha2::{Digest, Sha256};

use super::check::{client, without_url};
use super::manifest::{MAX_ARCHIVE_BYTES, Rejected, Release};
use super::{Context, InstallKind, State};
use crate::paths::Home;
use crate::thread::ThreadStore;

/// The largest `capy` executable unpacked from an archive (a gzip bomb stops here)
const MAX_BINARY_BYTES: u64 = 512 * 1024 * 1024;
/// How long the new binary may take to print its version
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// How long an install waits for another capy's check or install
const INSTALL_LOCK_WAIT: Duration = Duration::from_secs(600);

/// A name nobody else is using right now: pid, time and a counter
fn unique() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    format!(
        "{}-{nanos}-{}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// `~/.capy` and the directories below it are private to the user
fn create_private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

/// Write a whole file so readers see the old content or the new, never half of it
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        create_private_dir(dir)?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}",
        path.file_name().unwrap_or_default().to_string_lossy(),
        unique()
    ));
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_data()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn open_lock(home: &Path) -> io::Result<File> {
    create_private_dir(home)?;
    OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(home.join("update.lock"))
}

/// Take `update.lock` for a moment. None if somebody else keeps it for as long as `wait`. Not in async code
pub fn try_lock_for(home: &Path, wait: Duration) -> Option<File> {
    let file = open_lock(home).ok()?;
    let deadline = Instant::now() + wait;
    while file.try_lock().is_err() {
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Some(file)
}

/// Take `update.lock`: one updater at a time on this machine. Waits up to `wait` (polling, so it can be used
/// from async code), `Ok(None)` if it is still held then
pub async fn lock(home: &Path, wait: Duration) -> io::Result<Option<File>> {
    let file = open_lock(home)?;
    let deadline = Instant::now() + wait;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
    }
}

async fn lock_for_install(home: &Path) -> anyhow::Result<File> {
    lock(home, INSTALL_LOCK_WAIT)
        .await
        .context("couldn't take ~/.capy/update.lock")?
        .ok_or_else(|| anyhow!("another capy has been updating for 10 minutes; try again later"))
}

/// The same for the synchronous commands (`--rollback`, `--install-self`): they have nothing else to do meanwhile
fn lock_blocking(home: &Path) -> anyhow::Result<File> {
    create_private_dir(home)?;
    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .mode(0o600)
        .open(home.join("update.lock"))?;
    file.lock().context("couldn't take ~/.capy/update.lock")?;
    Ok(file)
}

/// The version `~/.capy/current` points to
pub fn current_version(home: &Path) -> Option<Version> {
    let target = fs::read_link(home.join("current")).ok()?;
    Version::parse(target.file_name()?.to_str()?).ok()
}

/// The complete version directories, oldest first
pub fn installed_versions(home: &Path) -> Vec<Version> {
    let Ok(entries) = fs::read_dir(home.join("versions")) else {
        return Vec::new();
    };
    let mut versions: Vec<Version> = entries
        .flatten()
        .filter(|entry| entry.path().join("capy").is_file())
        .filter_map(|entry| Version::parse(entry.file_name().to_str()?).ok())
        .collect();
    versions.sort();
    versions
}

fn version_dir(home: &Path, version: &Version) -> PathBuf {
    home.join("versions").join(version.to_string())
}

/// The executable of an installed version
pub fn exe(home: &Path, version: &Version) -> PathBuf {
    version_dir(home, version).join("capy")
}

/// Point `current` at `versions/<version>`: a new symlink, renamed over the old one in one step
fn flip(home: &Path, version: &Version) -> io::Result<()> {
    let tmp = home.join(format!(".current.tmp-{}", unique()));
    std::os::unix::fs::symlink(Path::new("versions").join(version.to_string()), &tmp)?;
    fs::rename(&tmp, home.join("current")).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// Download, verify and install a release, flip `current` to it and clean up old versions. Returns the version
/// installed. Running processes are untouched; new ones start the new version
pub async fn install(ctx: &Context, release: &Release) -> anyhow::Result<Version> {
    let _lock = lock_for_install(&ctx.home).await?;
    let result = install_locked(ctx, release).await;
    let mut state = State::load(&ctx.home);
    match &result {
        Ok((version, left)) => {
            if let Some(left) = left {
                state.previous = Some(left.clone());
            }
            state.installed = Some(version.clone());
            state.saw(version);
            // A newer release clears what was rolled back from
            state.skip.retain(|skipped| skipped > version);
            state.last_error = None;
        }
        Err(e) => state.last_error = Some(format!("{e:#}")),
    }
    state
        .save(&ctx.home)
        .context("couldn't write update.json")?;
    let (version, _) = result?;
    gc(ctx, &state);
    Ok(version)
}

/// Put the release in place and flip `current`. Returns the version and, if `current` moved, where it was
async fn install_locked(
    ctx: &Context,
    release: &Release,
) -> anyhow::Result<(Version, Option<Version>)> {
    let version = &release.version;
    let dest = version_dir(&ctx.home, version);
    let versions = ctx.home.join("versions");
    create_private_dir(&versions)?;
    if probe_blocking(dest.join("capy"), version.clone())
        .await
        .is_err()
    {
        let tmp = versions.join(format!(".tmp-{}", unique()));
        create_private_dir(&tmp)?;
        let staged = stage(release, &tmp).await;
        if let Err(e) = staged {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
        if dest.exists() {
            // A directory that doesn't run is not something a process can be executing; move it out of the way
            let broken = versions.join(format!(".tmp-{}", unique()));
            fs::rename(&dest, &broken)?;
            let _ = fs::remove_dir_all(&broken);
        }
        fs::rename(&tmp, &dest)
            .with_context(|| format!("couldn't move the new version to {}", dest.display()))?;
    }
    let old = current_version(&ctx.home);
    if old.as_ref() == Some(version) {
        return Ok((version.clone(), None));
    }
    flip(&ctx.home, version).context("couldn't switch ~/.capy/current")?;
    Ok((version.clone(), old))
}

/// Download into `tmp`, check it, unpack `capy` and run it
async fn stage(release: &Release, tmp: &Path) -> anyhow::Result<()> {
    let archive = tmp.join("archive.tar.gz");
    download(
        &release.asset.url,
        release.asset.size,
        &release.asset.sha256,
        &archive,
    )
    .await?;
    let exe = tmp.join("capy");
    let (from, to) = (archive.clone(), exe.clone());
    tokio::task::spawn_blocking(move || extract_capy(&from, &to)).await??;
    fs::remove_file(&archive)?;
    probe_blocking(exe, release.version.clone()).await
}

/// Stream the archive to `dest`, refusing anything but exactly `size` bytes with SHA-256 `sha256`
async fn download(url: &str, size: u64, sha256: &str, dest: &Path) -> anyhow::Result<()> {
    let limit = size.min(MAX_ARCHIVE_BYTES);
    let mut response = client()?
        .get(url)
        .send()
        .await
        .map_err(|e| anyhow!("{}", without_url(&e)))?;
    if !response.status().is_success() {
        let status = crate::llm::status_text(response.status());
        bail!("the release download answered {status}");
    }
    if response.content_length().is_some_and(|len| len > limit) {
        return Err(Rejected::TooLarge { limit }.into());
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dest)?;
    let mut hasher = Sha256::new();
    let mut got = 0u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| anyhow!("{}", without_url(&e)))?
    {
        got += chunk.len() as u64;
        if got > limit {
            return Err(Rejected::TooLarge { limit }.into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)?;
    }
    if got != size {
        return Err(Rejected::Truncated {
            expected: size,
            got,
        }
        .into());
    }
    let digest: String = hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    if !digest.eq_ignore_ascii_case(sha256) {
        return Err(Rejected::Hash.into());
    }
    file.sync_all()?;
    Ok(())
}

/// Take the regular file named `capy` at the top of the archive or one directory down (dist puts it in
/// `capy-cli-<target>/`). Only that file is written, by us, to `dest`: no path from the archive is ever used,
/// so nothing in it can escape the temporary directory
fn extract_capy(archive: &Path, dest: &Path) -> anyhow::Result<()> {
    let gz = flate2::read::GzDecoder::new(BufReader::new(File::open(archive)?));
    let mut tar = tar::Archive::new(gz);
    for entry in tar.entries().context("the archive is not a tar.gz")? {
        let mut entry = entry.context("the archive is damaged")?;
        let path = entry.path()?.into_owned();
        let is_capy =
            path.file_name().is_some_and(|name| name == "capy") && path.components().count() <= 2;
        if !is_capy || !entry.header().entry_type().is_file() {
            continue;
        }
        if entry.size() > MAX_BINARY_BYTES {
            return Err(Rejected::TooLarge {
                limit: MAX_BINARY_BYTES,
            }
            .into());
        }
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o755)
            .open(dest)?;
        let copied = io::copy(&mut (&mut entry).take(MAX_BINARY_BYTES), &mut out)?;
        if copied != entry.size() {
            bail!("the archive is damaged");
        }
        out.sync_all()?;
        return Ok(());
    }
    bail!("the archive has no capy executable")
}

async fn probe_blocking(exe: PathBuf, version: Version) -> anyhow::Result<()> {
    tokio::task::spawn_blocking(move || probe(&exe, &version)).await?
}

/// Run `<exe> --version` and expect `capy <version>`: catches a wrong architecture or a damaged file before
/// anything points at it
pub fn probe(exe: &Path, version: &Version) -> anyhow::Result<()> {
    let mut command = Command::new(exe);
    command
        .arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env("CAPY_NO_UPDATE", "1");
    let deadline = Instant::now() + PROBE_TIMEOUT;
    let mut child = loop {
        match crate::start::spawn(&mut command) {
            // Linux: a command that capy starts just now has the file open for writing too, until it is another program
            Err(e)
                if e.kind() == io::ErrorKind::ExecutableFileBusy && Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20));
            }
            child => {
                break child.with_context(|| {
                    format!(
                        "the new capy doesn't run on this machine ({})",
                        exe.display()
                    )
                })?;
            }
        }
    };
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "the new capy didn't answer --version within {} seconds",
                PROBE_TIMEOUT.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let mut stdout = String::new();
    if let Some(out) = child.stdout.take() {
        out.take(4096).read_to_string(&mut stdout).ok();
    }
    let expected = format!("capy {version}");
    if !status.success() || stdout.trim() != expected {
        bail!(
            "the new capy says `{}` to --version, expected `{expected}`",
            stdout.trim()
        );
    }
    Ok(())
}

/// Remove versions nobody needs: everything except `current`, `previous`, the running version and every
/// version a live daemon reports in `run/*.json`. Leftover temporary directories go too (we hold the lock, so
/// no install is writing them). Failures are ignored: the next install tries again
fn gc(ctx: &Context, state: &State) {
    let mut keep: Vec<Version> = daemon_versions(&ctx.home);
    keep.extend(current_version(&ctx.home));
    keep.extend(state.previous.clone());
    if ctx.kind == InstallKind::Managed {
        keep.push(ctx.running.clone());
    }
    let Ok(entries) = fs::read_dir(ctx.home.join("versions")) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let remove = if name.starts_with(".tmp-") {
            true
        } else {
            // Names that aren't versions are not ours to delete
            Version::parse(name).is_ok_and(|v| !keep.contains(&v))
        };
        if remove {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

/// The versions that live daemons report in `run/<thread>.json`. A daemon that was killed leaves its file behind but
/// not its lock, and keeps nothing
fn daemon_versions(home: &Path) -> Vec<Version> {
    let home = Home::new(home);
    let store = ThreadStore::new(home.clone());
    // Only the version is read: a newer capy may write the rest differently
    crate::daemon::with_run_file(&home)
        .into_iter()
        .filter(|id| store.is_live(*id))
        .filter_map(|id| fs::read(home.run_info_file(id)).ok())
        .filter_map(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .filter_map(|json| Version::parse(json.get("version")?.as_str()?).ok())
        .collect()
}

/// `capy update --rollback`: flip `current` back to the previous version and skip the one left until a newer
/// release. Returns (from, to). The caller tells the daemons that run `from`
pub fn rollback(ctx: &Context) -> anyhow::Result<(Version, Version)> {
    let _lock = lock_blocking(&ctx.home)?;
    let mut state = State::load(&ctx.home);
    let from = current_version(&ctx.home).ok_or_else(|| {
        anyhow!("no capy-managed version is installed (~/.capy/current is missing)")
    })?;
    let installed = installed_versions(&ctx.home);
    let to = state
        .previous
        .clone()
        .filter(|p| p != &from && installed.contains(p))
        // No record of the previous one: the newest installed version below the current one
        .or_else(|| installed.iter().filter(|v| *v < &from).max().cloned())
        .ok_or_else(|| anyhow!("there is no earlier version of capy installed to roll back to"))?;
    flip(&ctx.home, &to).context("couldn't switch ~/.capy/current")?;
    if !state.skip.contains(&from) {
        state.skip.push(from.clone());
    }
    state.previous = Some(from.clone());
    state.installed = Some(to.clone());
    state
        .save(&ctx.home)
        .context("couldn't write update.json")?;
    Ok((from, to))
}

/// What `--install-self` did
pub struct SelfInstall {
    pub exe: PathBuf,
    pub link: Option<PathBuf>,
    pub notes: Vec<String>,
}

/// `capy update --install-self`, run by install.sh from the unpacked archive: copy this executable to
/// `versions/<v>/capy`, point `current` at it and link `~/.local/bin/capy` to `~/.capy/current/capy`
pub fn install_self(ctx: &Context) -> anyhow::Result<SelfInstall> {
    let src = ctx
        .exe
        .clone()
        .ok_or_else(|| anyhow!("couldn't find this executable's path"))?;
    let _lock = lock_blocking(&ctx.home)?;
    let version = &ctx.running;
    let versions = ctx.home.join("versions");
    create_private_dir(&versions)?;
    let dest = version_dir(&ctx.home, version);
    if probe(&dest.join("capy"), version).is_err() {
        let tmp = versions.join(format!(".tmp-{}", unique()));
        create_private_dir(&tmp)?;
        let staged = (|| {
            let exe = tmp.join("capy");
            fs::copy(&src, &exe).with_context(|| format!("couldn't copy {}", src.display()))?;
            fs::set_permissions(&exe, fs::Permissions::from_mode(0o755))?;
            probe(&exe, version)
        })();
        if let Err(e) = staged {
            let _ = fs::remove_dir_all(&tmp);
            return Err(e);
        }
        if dest.exists() {
            let broken = versions.join(format!(".tmp-{}", unique()));
            fs::rename(&dest, &broken)?;
            let _ = fs::remove_dir_all(&broken);
        }
        fs::rename(&tmp, &dest)?;
    }
    let mut state = State::load(&ctx.home);
    if let Some(old) = current_version(&ctx.home).filter(|old| old != version) {
        state.previous = Some(old);
    }
    flip(&ctx.home, version).context("couldn't switch ~/.capy/current")?;
    state.installed = Some(version.clone());
    state.saw(version);
    state.skip.retain(|skipped| skipped > version);
    state.save(&ctx.home)?;

    let mut notes = Vec::new();
    let link = match &ctx.bin_dir {
        Some(bin) => link_bin(&ctx.home, bin, &mut notes)?,
        None => None,
    };
    if let Some(bin) = &ctx.bin_dir {
        let on_path = std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| &dir == bin));
        if !on_path {
            notes.push(format!(
                "{} is not on your PATH. Add it, e.g. in ~/.zshrc or ~/.bashrc:\n  export PATH=\"{}:$PATH\"",
                bin.display(),
                bin.display()
            ));
        }
    }
    gc(ctx, &state);
    Ok(SelfInstall {
        exe: dest.join("capy"),
        link,
        notes,
    })
}

/// `<bin>/capy -> <home>/current/capy`. Replaces a symlink, never a regular file someone else put there
fn link_bin(home: &Path, bin: &Path, notes: &mut Vec<String>) -> anyhow::Result<Option<PathBuf>> {
    fs::create_dir_all(bin).with_context(|| format!("couldn't create {}", bin.display()))?;
    let link = bin.join("capy");
    let target = home.join("current/capy");
    match fs::symlink_metadata(&link) {
        Ok(meta) if !meta.file_type().is_symlink() => {
            notes.push(format!(
                "{} already exists and is not a link, so it was left alone. Remove it to use the installed capy.",
                link.display()
            ));
            return Ok(None);
        }
        _ => {}
    }
    let tmp = bin.join(format!(".capy.tmp-{}", unique()));
    std::os::unix::fs::symlink(&target, &tmp)?;
    fs::rename(&tmp, &link).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })?;
    Ok(Some(link))
}

#[cfg(test)]
mod tests {
    use super::super::tests::{
        Server, TEST_TARGET, TestKey, archive, archive_printing, context, sha256_hex,
    };
    use super::*;
    use crate::thread::ThreadId;
    use crate::update::manifest::Asset;

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    fn block<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn release(server: &Server, key: &TestKey, version: &str) -> Release {
        let m = server.publish(key, TEST_TARGET, version, &archive(TEST_TARGET, version));
        Release {
            version: v(version),
            asset: m.assets[TEST_TARGET].clone(),
            notes: None,
        }
    }

    #[test]
    fn a_new_version_that_is_still_open_for_writing_gets_a_moment() {
        let dir = tempfile::tempdir().unwrap();
        let exe = dir.path().join("capy");
        fs::write(&exe, "#!/bin/sh\necho capy 0.4.0\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let writer = OpenOptions::new().append(true).open(&exe).unwrap();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                std::thread::sleep(Duration::from_millis(200));
                drop(writer);
            });
            probe(&exe, &Version::parse("0.4.0").unwrap()).unwrap();
        });
    }

    #[test]
    fn install_lays_out_versions_and_flips_current() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let (server, key) = (Server::start(), TestKey::new());
        let ctx = context(h, &server, &key, "0.3.0");

        assert_eq!(
            block(install(&ctx, &release(&server, &key, "0.4.0"))).unwrap(),
            v("0.4.0")
        );
        assert!(h.join("versions/0.4.0/capy").is_file());
        assert_eq!(
            fs::read_link(h.join("current")).unwrap(),
            Path::new("versions/0.4.0")
        );
        assert_eq!(current_version(h), Some(v("0.4.0")));
        // Only the binary, executable, nothing else from the archive
        let mode = fs::metadata(h.join("versions/0.4.0/capy"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755);
        assert!(!h.join("versions/0.4.0/README.md").exists());
        assert!(!h.join("versions/0.4.0/archive.tar.gz").exists());
        // The flipped link runs the new version
        let out = Command::new(h.join("current/capy"))
            .arg("--version")
            .output()
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "capy 0.4.0");

        // The next one: previous is recorded, nothing temporary left behind
        let ctx = context(h, &server, &key, "0.4.0");
        block(install(&ctx, &release(&server, &key, "0.5.0"))).unwrap();
        assert_eq!(current_version(h), Some(v("0.5.0")));
        let state = State::load(h);
        assert_eq!(state.previous, Some(v("0.4.0")));
        assert_eq!(state.installed, Some(v("0.5.0")));
        let names: Vec<_> = fs::read_dir(h.join("versions"))
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert!(
            names
                .iter()
                .all(|n| !n.to_string_lossy().starts_with(".tmp")),
            "{names:?}"
        );
        assert!(!h.join(".current.tmp").exists());
    }

    #[test]
    fn a_version_directory_in_use_is_never_rewritten() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let (server, key) = (Server::start(), TestKey::new());
        let ctx = context(h, &server, &key, "0.3.0");
        let r = release(&server, &key, "0.4.0");
        block(install(&ctx, &r)).unwrap();
        let inode = |p: &Path| std::os::unix::fs::MetadataExt::ino(&fs::metadata(p).unwrap());
        let before = inode(&h.join("versions/0.4.0/capy"));
        // Installing the same version again keeps the file (and downloads nothing)
        let hits = server.hits().len();
        block(install(&ctx, &r)).unwrap();
        assert_eq!(inode(&h.join("versions/0.4.0/capy")), before);
        assert_eq!(server.hits().len(), hits);
    }

    #[test]
    fn bad_downloads_are_refused_and_leave_nothing() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let (server, key) = (Server::start(), TestKey::new());
        let ctx = context(h, &server, &key, "0.3.0");
        let good = release(&server, &key, "0.4.0");
        let path = "/releases/download/v0.4.0/capy-cli-x86_64-unknown-linux-musl.tar.gz";

        let mut wrong_hash = good.clone();
        wrong_hash.asset.sha256 = "00".repeat(32);
        let error = block(install(&ctx, &wrong_hash)).unwrap_err();
        assert_eq!(error.downcast_ref::<Rejected>(), Some(&Rejected::Hash));

        // Bigger than the manifest says
        let mut small = good.clone();
        small.asset.size -= 1;
        let error = block(install(&ctx, &small)).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<Rejected>(),
                Some(Rejected::TooLarge { .. })
            ),
            "{error}"
        );
        // Smaller
        let mut big = good.clone();
        big.asset.size += 1;
        let error = block(install(&ctx, &big)).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<Rejected>(),
                Some(Rejected::Truncated { .. })
            ),
            "{error}"
        );

        // The archive holds a binary of another version (or another architecture: it wouldn't run)
        let liar = archive_printing(TEST_TARGET, "capy 9.9.9");
        server.put(path, liar.clone());
        let lying = Release {
            asset: Asset {
                sha256: sha256_hex(&liar),
                size: liar.len() as u64,
                ..good.asset.clone()
            },
            ..good.clone()
        };
        let error = block(install(&ctx, &lying)).unwrap_err();
        assert!(
            error.to_string().contains("expected `capy 0.4.0`"),
            "{error}"
        );

        // Not an archive
        server.put(path, b"<html>".to_vec());
        let html = Release {
            asset: Asset {
                sha256: sha256_hex(b"<html>"),
                size: 6,
                ..good.asset.clone()
            },
            ..good
        };
        assert!(block(install(&ctx, &html)).is_err());

        assert!(current_version(h).is_none(), "current never moved");
        assert!(installed_versions(h).is_empty());
        let left: Vec<_> = fs::read_dir(h.join("versions"))
            .unwrap()
            .flatten()
            .collect();
        assert!(left.is_empty(), "{left:?}");
        assert!(State::load(h).last_error.is_some());
    }

    #[test]
    fn archive_paths_are_never_used() {
        let dir = tempfile::tempdir().unwrap();
        // An archive with an escaping path and a symlink named capy, plus the real one deeper than allowed
        let mut builder = tar::Builder::new(flate2::write::GzEncoder::new(
            Vec::new(),
            flate2::Compression::fast(),
        ));
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        header.set_cksum();
        builder
            .append_link(&mut header, "x/capy", "/bin/sh")
            .unwrap();
        let mut header = tar::Header::new_gnu();
        header.set_size(2);
        header.set_mode(0o755);
        header.set_cksum();
        builder
            .append_data(&mut header, "a/b/capy", &b"hi"[..])
            .unwrap();
        let bytes = builder.into_inner().unwrap().finish().unwrap();
        let archive = dir.path().join("a.tar.gz");
        fs::write(&archive, bytes).unwrap();
        let error = extract_capy(&archive, &dir.path().join("out")).unwrap_err();
        assert!(error.to_string().contains("no capy executable"), "{error}");
        assert!(!dir.path().join("out").exists());
    }

    #[test]
    fn rollback_flips_back_and_skips() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let (server, key) = (Server::start(), TestKey::new());
        block(install(
            &context(h, &server, &key, "0.3.0"),
            &release(&server, &key, "0.4.0"),
        ))
        .unwrap();
        block(install(
            &context(h, &server, &key, "0.4.0"),
            &release(&server, &key, "0.5.0"),
        ))
        .unwrap();

        let ctx = context(h, &server, &key, "0.5.0");
        assert_eq!(rollback(&ctx).unwrap(), (v("0.5.0"), v("0.4.0")));
        assert_eq!(current_version(h), Some(v("0.4.0")));
        let state = State::load(h);
        assert_eq!(state.skip, [v("0.5.0")]);
        assert_eq!(state.previous, Some(v("0.5.0")));

        // auto won't put it back: the check holds it
        let back = context(h, &server, &key, "0.4.0");
        let outcome = block(crate::update::check::check(&back, true)).unwrap();
        assert!(
            matches!(outcome, crate::update::Outcome::Held(_)),
            "{outcome:?}"
        );

        // A newer release clears the skip
        block(install(&back, &release(&server, &key, "0.6.0"))).unwrap();
        assert!(State::load(h).skip.is_empty());
    }

    #[test]
    fn rollback_without_a_record_uses_the_newest_older_version() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let (server, key) = (Server::start(), TestKey::new());
        let ctx = context(h, &server, &key, "0.3.0");
        assert!(
            rollback(&ctx)
                .unwrap_err()
                .to_string()
                .contains("no capy-managed version")
        );
        block(install(&ctx, &release(&server, &key, "0.4.0"))).unwrap();
        assert!(
            rollback(&ctx)
                .unwrap_err()
                .to_string()
                .contains("no earlier version")
        );
        for v in ["0.2.0", "0.3.5"] {
            fs::create_dir_all(h.join("versions").join(v)).unwrap();
            fs::write(h.join("versions").join(v).join("capy"), "").unwrap();
        }
        fs::remove_file(h.join("update.json")).unwrap();
        assert_eq!(rollback(&ctx).unwrap().1, v("0.3.5"));
    }

    #[test]
    fn gc_keeps_versions_in_use() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let (server, key) = (Server::start(), TestKey::new());
        for old in ["0.1.0", "0.2.0", "0.2.5", "0.3.0"] {
            fs::create_dir_all(h.join("versions").join(old)).unwrap();
            fs::write(h.join("versions").join(old).join("capy"), "").unwrap();
        }
        fs::create_dir_all(h.join("versions/.tmp-stale")).unwrap();
        fs::create_dir_all(h.join("versions/not-a-version")).unwrap();
        // A live daemon still runs 0.2.0. One that ran 0.1.0 was killed
        let run_home = Home::new(h);
        let [live, dead] = [ThreadId::new(), ThreadId::new()];
        let _lock = ThreadStore::new(run_home.clone()).lock(live).unwrap();
        for (id, version) in [(live, "0.2.0"), (dead, "0.1.0")] {
            let info = serde_json::json!({"pid": 4242, "version": version, "state": "hibernating"});
            fs::write(run_home.run_info_file(id), info.to_string()).unwrap();
        }
        fs::write(h.join("run/broken.json"), "{").unwrap();
        // current = 0.3.0 before the update; this process runs 0.2.5
        flip(h, &v("0.3.0")).unwrap();
        let mut state = State::load(h);
        state.installed = Some(v("0.3.0"));
        state.save(h).unwrap();

        let ctx = context(h, &server, &key, "0.2.5");
        block(install(&ctx, &release(&server, &key, "0.4.0"))).unwrap();
        assert_eq!(
            installed_versions(h),
            [v("0.2.0"), v("0.2.5"), v("0.3.0"), v("0.4.0")],
            "0.1.0 is the only one nobody uses"
        );
        assert!(!h.join("versions/.tmp-stale").exists());
        assert!(h.join("versions/not-a-version").exists());
        assert_eq!(State::load(h).previous, Some(v("0.3.0")));
    }

    #[test]
    fn install_self_sets_up_the_layout_and_the_link() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let (server, key) = (Server::start(), TestKey::new());
        // install.sh runs the unpacked archive's capy
        let unpacked = tempfile::tempdir().unwrap();
        let exe = unpacked.path().join("capy");
        fs::write(&exe, "#!/bin/sh\necho 'capy 0.4.0'\n").unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o755)).unwrap();
        let mut ctx = context(h, &server, &key, "0.4.0");
        ctx.exe = Some(exe);
        ctx.kind = InstallKind::Other;

        let report = install_self(&ctx).unwrap();
        assert_eq!(report.exe, h.join("versions/0.4.0/capy"));
        assert_eq!(current_version(h), Some(v("0.4.0")));
        let link = h.join("bin/capy");
        assert_eq!(report.link.as_deref(), Some(link.as_path()));
        assert_eq!(fs::read_link(&link).unwrap(), h.join("current/capy"));
        let out = Command::new(&link).arg("--version").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "capy 0.4.0");
        assert!(
            report.notes.iter().any(|n| n.contains("not on your PATH")),
            "{:?}",
            report.notes
        );

        // Running it again is harmless; a regular file at the link is left alone
        install_self(&ctx).unwrap();
        fs::remove_file(&link).unwrap();
        fs::write(&link, "mine").unwrap();
        let report = install_self(&ctx).unwrap();
        assert!(report.link.is_none());
        assert_eq!(fs::read_to_string(&link).unwrap(), "mine");
    }
}

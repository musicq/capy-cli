//! The update check: one unauthenticated GET of `latest.json` and one of its signature, from the release
//! download URL (a redirect to a static file, not the GitHub API, so no rate limit applies).
//!
//! Machine-wide: `update.lock` makes ten open TUIs one request, and `last_check` in `update.json` spaces
//! background checks by `[update] check_interval_hours`. A 404 or a network error is "no information": the
//! background check says nothing and tries again at the next interval

use std::time::Duration;

use anyhow::{Context as _, anyhow};

use super::manifest::{self, MAX_MANIFEST_BYTES, Policy, Rejected, Release};
use super::{Context, State, install, now_secs};

/// How long the manifest and its signature may take, together
const CHECK_TIMEOUT: Duration = Duration::from_secs(20);
/// How long an explicit `capy update` waits for another capy's check or install to finish
const EXPLICIT_LOCK_WAIT: Duration = Duration::from_secs(600);
/// The background check only waits out a moment's contention: a child forked by another thread holds the
/// lock's file description until it execs
const BACKGROUND_LOCK_WAIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// A verified release this capy may install
    Available(Release),
    /// The newest release is the running version (or older)
    UpToDate,
    /// The release exists but is held back: rolled back from, or marked bad
    Held(String),
    /// Nothing to go on: no release published, offline, another capy is checking, checked recently
    NoInfo(String),
}

pub(crate) fn client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("capy/{}", crate::proto::VERSION))
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .build()
}

/// Check for a release. `explicit` is `capy update`: it waits for the lock and ignores the interval. The
/// background check gives up if another capy holds the lock for more than a second, and does nothing if a check is not due.
/// Errors are refusals (bad signature, replay, …) and are also recorded as `last_error`
pub async fn check(ctx: &Context, explicit: bool) -> anyhow::Result<Outcome> {
    let wait = if explicit {
        EXPLICIT_LOCK_WAIT
    } else {
        BACKGROUND_LOCK_WAIT
    };
    let Some(_lock) = install::lock(&ctx.home, wait).await? else {
        return Ok(Outcome::NoInfo(
            "another capy is checking for updates".into(),
        ));
    };
    let mut state = State::load(&ctx.home);
    if !explicit
        && let Some(last) = state.last_check
        && now_secs().saturating_sub(last) < ctx.settings.check_interval.as_secs()
    {
        return Ok(Outcome::NoInfo("checked recently".into()));
    }
    let Some(target) = ctx.target else {
        return Ok(Outcome::NoInfo(
            "capy publishes no release for this platform".into(),
        ));
    };
    state.last_check = Some(now_secs());
    let result = fetch_and_evaluate(ctx, &mut state, target).await;
    state.last_error = match &result {
        Ok(_) => None,
        Err(e) => Some(format!("{e:#}")),
    };
    state
        .save(&ctx.home)
        .context("couldn't write update.json")?;
    result
}

async fn fetch_and_evaluate(
    ctx: &Context,
    state: &mut State,
    target: &str,
) -> anyhow::Result<Outcome> {
    let url = ctx.manifest_url(ctx.settings.pin.as_ref());
    let client = client()?;
    let fetched = tokio::time::timeout(CHECK_TIMEOUT, async {
        let body = fetch(&client, &url, MAX_MANIFEST_BYTES).await?;
        let signature = fetch(&client, &format!("{url}.minisig"), MAX_MANIFEST_BYTES).await?;
        anyhow::Ok(body.zip(signature))
    })
    .await;
    let (body, signature) = match fetched {
        Err(_) => return Ok(Outcome::NoInfo("the check timed out".into())),
        Ok(Err(e)) if e.downcast_ref::<Rejected>().is_some() => return Err(e),
        Ok(Err(e)) => return Ok(Outcome::NoInfo(format!("{e:#}"))),
        Ok(Ok(None)) => return Ok(Outcome::NoInfo("no release is published".into())),
        Ok(Ok(Some(found))) => found,
    };
    let signature = String::from_utf8(signature).map_err(|_| Rejected::BadSignature)?;
    let (manifest, version) = manifest::verify(&body, &signature, &ctx.keys)?;
    let highest_seen = state.highest_seen.clone();
    // Remember it before the rules: a replayed older manifest must not lower what was seen
    state.saw(&version);
    let prefix = ctx.url_prefix();
    let policy = Policy {
        running: &ctx.running,
        highest_seen: highest_seen.as_ref(),
        skip: &state.skip,
        bad: &state.bad,
        pin: ctx.settings.pin.as_ref(),
        target,
        url_prefix: &prefix,
    };
    match manifest::evaluate(&manifest, &version, &policy) {
        Ok(Some(release)) => Ok(Outcome::Available(release)),
        Ok(None) | Err(Rejected::NotNewer { .. }) => Ok(Outcome::UpToDate),
        Err(held @ (Rejected::Skipped(_) | Rejected::Bad(_))) => {
            Ok(Outcome::Held(held.to_string()))
        }
        Err(rejected) => Err(rejected.into()),
    }
}

/// GET `url` into memory, refusing more than `limit` bytes. `Ok(None)` is a 404
pub(crate) async fn fetch(
    client: &reqwest::Client,
    url: &str,
    limit: usize,
) -> anyhow::Result<Option<Vec<u8>>> {
    let mut response = client
        .get(url)
        .send()
        .await
        .map_err(|e| anyhow!("{}", without_url(&e)))?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        let status = crate::llm::status_text(response.status());
        return Err(anyhow!("the release server answered {status}"));
    }
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Err(Rejected::TooLarge {
            limit: limit as u64,
        }
        .into());
    }
    let mut body = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| anyhow!("{}", without_url(&e)))?
    {
        if body.len() + chunk.len() > limit {
            return Err(Rejected::TooLarge {
                limit: limit as u64,
            }
            .into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

/// reqwest's messages repeat the URL; the user knows where capy looks, and a mirror URL may hold a token
pub(crate) fn without_url(error: &reqwest::Error) -> String {
    let kind = if error.is_timeout() {
        "timed out"
    } else if error.is_connect() {
        "couldn't connect to the release server"
    } else {
        "the download failed"
    };
    match std::error::Error::source(error) {
        Some(source) => format!("{kind}: {source}"),
        None => kind.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Server, TEST_TARGET, TestKey, archive, context};
    use super::*;
    use crate::update::manifest::MAX_MANIFEST_BYTES;
    use semver::Version;

    fn block<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn a_newer_signed_release_is_available() {
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        let ctx = context(home.path(), &server, &key, "0.3.0");
        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));
        let Outcome::Available(release) = block(check(&ctx, true)).unwrap() else {
            panic!()
        };
        assert_eq!(release.version, Version::parse("0.4.0").unwrap());
        // Only the static files, never an API
        assert_eq!(
            server.hits(),
            [
                "/releases/latest/download/latest.json",
                "/releases/latest/download/latest.json.minisig"
            ]
        );
        let state = State::load(home.path());
        assert!(state.last_check.is_some());
        assert_eq!(state.latest, Some(Version::parse("0.4.0").unwrap()));
        assert_eq!(state.last_error, None);
    }

    #[test]
    fn nothing_published_is_no_information() {
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        let ctx = context(home.path(), &server, &key, "0.3.0");
        assert!(matches!(
            block(check(&ctx, true)).unwrap(),
            Outcome::NoInfo(_)
        ));
        // A manifest without its signature is no information either
        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));
        server.remove("/releases/latest/download/latest.json.minisig");
        assert!(matches!(
            block(check(&ctx, true)).unwrap(),
            Outcome::NoInfo(_)
        ));
        // Unreachable server
        let mut offline = context(home.path(), &server, &key, "0.3.0");
        offline.base_url = "http://127.0.0.1:9/releases".into();
        assert!(matches!(
            block(check(&offline, true)).unwrap(),
            Outcome::NoInfo(_)
        ));
    }

    #[test]
    fn background_checks_wait_for_the_interval_and_the_lock() {
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        let ctx = context(home.path(), &server, &key, "0.3.0");
        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));
        assert!(matches!(
            block(check(&ctx, false)).unwrap(),
            Outcome::Available(_)
        ));
        assert_eq!(
            block(check(&ctx, false)).unwrap(),
            Outcome::NoInfo("checked recently".into())
        );
        assert_eq!(server.hits().len(), 2);
        // An explicit check ignores the interval
        assert!(matches!(
            block(check(&ctx, true)).unwrap(),
            Outcome::Available(_)
        ));

        // Someone else holds update.lock: the background check gives up without a request
        let mut state = State::load(home.path());
        state.last_check = None;
        state.save(home.path()).unwrap();
        // (a program that another test starts just now may still have the last one)
        let held = block(install::lock(home.path(), Duration::from_secs(5)))
            .unwrap()
            .unwrap();
        let hits = server.hits().len();
        assert!(matches!(
            block(check(&ctx, false)).unwrap(),
            Outcome::NoInfo(_)
        ));
        assert_eq!(server.hits().len(), hits);
        drop(held);
    }

    #[test]
    fn refusals_are_errors_and_recorded() {
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));
        // Signed by a key this build doesn't trust
        let other = TestKey::new();
        let ctx = context(home.path(), &server, &other, "0.3.0");
        let error = block(check(&ctx, true)).unwrap_err();
        assert_eq!(
            error.downcast_ref::<Rejected>(),
            Some(&Rejected::BadSignature)
        );
        assert!(
            State::load(home.path())
                .last_error
                .unwrap()
                .contains("not signed")
        );
        // An oversized manifest
        server.put(
            "/releases/latest/download/latest.json",
            vec![b' '; MAX_MANIFEST_BYTES + 1],
        );
        let ctx = context(home.path(), &server, &key, "0.3.0");
        let error = block(check(&ctx, true)).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<Rejected>(),
                Some(Rejected::TooLarge { .. })
            ),
            "{error}"
        );
    }

    #[test]
    fn replays_skips_and_older_releases() {
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        let ctx = context(home.path(), &server, &key, "0.3.0");
        server.publish(&key, TEST_TARGET, "0.5.0", &archive(TEST_TARGET, "0.5.0"));
        assert!(matches!(
            block(check(&ctx, true)).unwrap(),
            Outcome::Available(_)
        ));
        // An attacker serves the old (validly signed) 0.4.0 manifest again
        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));
        let error = block(check(&ctx, true)).unwrap_err();
        assert!(
            matches!(
                error.downcast_ref::<Rejected>(),
                Some(Rejected::Replayed { .. })
            ),
            "{error}"
        );
        assert_eq!(
            State::load(home.path()).highest_seen,
            Some(Version::parse("0.5.0").unwrap())
        );

        // Running something newer than the latest release
        let newer = context(home.path(), &server, &key, "0.9.0");
        assert_eq!(block(check(&newer, true)).unwrap(), Outcome::UpToDate);

        // A rolled-back version is held
        server.publish(&key, TEST_TARGET, "0.5.0", &archive(TEST_TARGET, "0.5.0"));
        let mut state = State::load(home.path());
        state.skip = vec![Version::parse("0.5.0").unwrap()];
        state.save(home.path()).unwrap();
        assert!(matches!(
            block(check(&ctx, true)).unwrap(),
            Outcome::Held(_)
        ));
    }

    #[test]
    fn a_pin_fetches_that_versions_manifest() {
        let home = tempfile::tempdir().unwrap();
        let (server, key) = (Server::start(), TestKey::new());
        server.publish(&key, TEST_TARGET, "0.4.0", &archive(TEST_TARGET, "0.4.0"));
        server.publish(&key, TEST_TARGET, "0.5.0", &archive(TEST_TARGET, "0.5.0"));
        let mut ctx = context(home.path(), &server, &key, "0.5.0");
        ctx.settings.pin = Some(Version::parse("0.4.0").unwrap());
        let Outcome::Available(release) = block(check(&ctx, true)).unwrap() else {
            panic!()
        };
        assert_eq!(release.version, Version::parse("0.4.0").unwrap());
        assert_eq!(server.hits()[0], "/releases/download/v0.4.0/latest.json");
    }
}

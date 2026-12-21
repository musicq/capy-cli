//! `latest.json`, the signed description of a release, and the checks that decide whether capy may install it
//! (section 7.3 of docs/design/daemon.md).
//!
//! Order matters: the signature is checked on the raw bytes before anything in them is believed. Only then
//! are the version rules applied (no downgrade, no replay below the highest version seen, nothing the user
//! rolled back from), then the asset for this platform is picked and its URL checked against the pinned prefix.
//! The download's size and hash are checked by install.rs against the values chosen here

use std::collections::BTreeMap;
use std::fmt;

use minisign_verify::{PublicKey, Signature};
use semver::Version;
use serde::{Deserialize, Serialize};

/// `latest.json` and its signature are a few kilobytes; anything bigger is not ours
pub const MAX_MANIFEST_BYTES: usize = 64 * 1024;
/// The largest archive capy agrees to download, whatever the manifest says (a release is about 10 MB)
pub const MAX_ARCHIVE_BYTES: u64 = 256 * 1024 * 1024;

/// The manifest as published. Unknown fields are ignored so later releases can add some
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub schema: u32,
    pub version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub published: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// The daemon protocol range of that release (section 4). Not used until there is a protocol
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<Protocol>,
    /// By target triple
    pub assets: BTreeMap<String, Asset>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Protocol {
    pub min: u32,
    pub max: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asset {
    pub url: String,
    /// Lowercase hex
    pub sha256: String,
    pub size: u64,
}

/// A release this capy may install: the manifest passed every check
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub version: Version,
    pub asset: Asset,
    pub notes: Option<String>,
}

/// Why a manifest or a download was refused. The text is shown to the user and kept in update.json
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Rejected {
    /// This build has no release key (docs/release.md)
    NoKeys,
    /// Not signed by any key in this build, or not a minisign signature at all
    BadSignature,
    /// Signed, but not a manifest this capy understands
    Malformed(String),
    /// Not newer than the running version
    NotNewer { offered: Version, running: Version },
    /// Older than a manifest already seen: an old signed manifest replayed
    Replayed {
        offered: Version,
        highest_seen: Version,
    },
    /// The user rolled back from it
    Skipped(Version),
    /// Its daemon failed to start before
    Bad(Version),
    /// Pinned to another version
    NotPinned { offered: Version, pin: Version },
    /// No archive for this platform
    NoAsset(String),
    /// The archive isn't under the release download URL
    UrlPrefix(String),
    /// Bigger than the manifest says, or than capy accepts
    TooLarge { limit: u64 },
    /// Shorter than the manifest says
    Truncated { expected: u64, got: u64 },
    /// The download isn't what was signed
    Hash,
}

impl fmt::Display for Rejected {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejected::NoKeys => write!(
                f,
                "this build of capy has no release key, so it can't verify updates"
            ),
            Rejected::BadSignature => write!(
                f,
                "the release manifest is not signed by a capy release key"
            ),
            Rejected::Malformed(why) => write!(f, "the release manifest is malformed: {why}"),
            Rejected::NotNewer { offered, running } => {
                write!(
                    f,
                    "the release manifest offers {offered}, which is not newer than {running}"
                )
            }
            Rejected::Replayed {
                offered,
                highest_seen,
            } => write!(
                f,
                "the release manifest offers {offered}, older than {highest_seen} seen before; refusing a replayed manifest"
            ),
            Rejected::Skipped(v) => {
                write!(f, "{v} was rolled back from; waiting for a newer release")
            }
            Rejected::Bad(v) => write!(
                f,
                "{v} is marked bad (its background process failed to start)"
            ),
            Rejected::NotPinned { offered, pin } => {
                write!(
                    f,
                    "the release manifest offers {offered}, but update.pin is {pin}"
                )
            }
            Rejected::NoAsset(target) => write!(f, "the release has no archive for {target}"),
            Rejected::UrlPrefix(url) => {
                write!(f, "the archive URL is not a capy release download: {url}")
            }
            Rejected::TooLarge { limit } => write!(f, "the download is larger than {limit} bytes"),
            Rejected::Truncated { expected, got } => {
                write!(
                    f,
                    "the download is {got} bytes, the release manifest says {expected}"
                )
            }
            Rejected::Hash => write!(
                f,
                "the download's SHA-256 does not match the release manifest"
            ),
        }
    }
}

impl std::error::Error for Rejected {}

/// Check the signature of `body` against `keys`, then parse it. Nothing in an unsigned body is looked at
pub fn verify(
    body: &[u8],
    signature: &str,
    keys: &[PublicKey],
) -> Result<(Manifest, Version), Rejected> {
    if keys.is_empty() {
        return Err(Rejected::NoKeys);
    }
    let signature = Signature::decode(signature).map_err(|_| Rejected::BadSignature)?;
    // Only pre-hashed Ed25519 and SLH-DSA: the legacy mode is what minisign stopped producing in 0.8
    if !keys
        .iter()
        .any(|key| key.verify(body, &signature, false).is_ok())
    {
        return Err(Rejected::BadSignature);
    }
    let manifest: Manifest =
        serde_json::from_slice(body).map_err(|e| Rejected::Malformed(e.to_string()))?;
    if manifest.schema != 1 {
        return Err(Rejected::Malformed(format!(
            "unknown schema {}",
            manifest.schema
        )));
    }
    let version = Version::parse(&manifest.version)
        .map_err(|e| Rejected::Malformed(format!("version `{}`: {e}", manifest.version)))?;
    Ok((manifest, version))
}

/// What the version rules compare a manifest against
pub struct Policy<'a> {
    pub running: &'a Version,
    pub highest_seen: Option<&'a Version>,
    pub skip: &'a [Version],
    pub bad: &'a [Version],
    /// `[update] pin`: only this version is acceptable, older or newer
    pub pin: Option<&'a Version>,
    /// The target triple of this build
    pub target: &'a str,
    /// Asset URLs must start with this (`…/releases/download/`)
    pub url_prefix: &'a str,
}

/// Apply the version rules and pick this platform's asset. `Ok(None)`: the manifest is fine and offers the
/// running version, nothing to do
pub fn evaluate(
    manifest: &Manifest,
    version: &Version,
    policy: &Policy<'_>,
) -> Result<Option<Release>, Rejected> {
    if let Some(pin) = policy.pin {
        // An explicit pin may go down: the manifest is that version's own, so a replay can't move it elsewhere
        if version != pin {
            return Err(Rejected::NotPinned {
                offered: version.clone(),
                pin: pin.clone(),
            });
        }
        if version == policy.running {
            return Ok(None);
        }
    } else {
        if version == policy.running {
            return Ok(None);
        }
        if version < policy.running {
            return Err(Rejected::NotNewer {
                offered: version.clone(),
                running: policy.running.clone(),
            });
        }
        if let Some(seen) = policy.highest_seen
            && version < seen
        {
            return Err(Rejected::Replayed {
                offered: version.clone(),
                highest_seen: seen.clone(),
            });
        }
        if policy.skip.contains(version) {
            return Err(Rejected::Skipped(version.clone()));
        }
    }
    if policy.bad.contains(version) {
        return Err(Rejected::Bad(version.clone()));
    }
    let asset = manifest
        .assets
        .get(policy.target)
        .ok_or_else(|| Rejected::NoAsset(policy.target.to_string()))?;
    // The prefix ends in `/`; refuse `..` so `…/download/../../elsewhere` can't climb out of it
    if !asset.url.starts_with(policy.url_prefix)
        || asset.url.contains("/../")
        || asset.url.contains('?')
    {
        return Err(Rejected::UrlPrefix(asset.url.clone()));
    }
    if asset.size > MAX_ARCHIVE_BYTES {
        return Err(Rejected::TooLarge {
            limit: MAX_ARCHIVE_BYTES,
        });
    }
    if asset.sha256.len() != 64 || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(Rejected::Malformed(format!(
            "sha256 of {} is not 64 hex digits",
            policy.target
        )));
    }
    Ok(Some(Release {
        version: version.clone(),
        asset: asset.clone(),
        notes: manifest.notes.clone(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update::tests::TestKey;

    const PREFIX: &str = "https://github.com/musicq/capy-cli/releases/download/";
    const TARGET: &str = "aarch64-apple-darwin";

    fn manifest(version: &str) -> Manifest {
        let mut assets = BTreeMap::new();
        assets.insert(
            TARGET.to_string(),
            Asset {
                url: format!("{PREFIX}v{version}/capy-cli-{TARGET}.tar.gz"),
                sha256: "ab".repeat(32),
                size: 1000,
            },
        );
        Manifest {
            schema: 1,
            version: version.into(),
            published: None,
            notes: None,
            protocol: Some(Protocol { min: 1, max: 1 }),
            assets,
        }
    }

    fn v(text: &str) -> Version {
        Version::parse(text).unwrap()
    }

    fn policy<'a>(running: &'a Version) -> Policy<'a> {
        Policy {
            running,
            highest_seen: None,
            skip: &[],
            bad: &[],
            pin: None,
            target: TARGET,
            url_prefix: PREFIX,
        }
    }

    #[test]
    fn a_good_signature_verifies_and_parses() {
        let key = TestKey::new();
        let body = serde_json::to_vec(&manifest("0.4.0")).unwrap();
        let (parsed, version) = verify(&body, &key.sign(&body), &[key.public()]).unwrap();
        assert_eq!(version, v("0.4.0"));
        assert_eq!(parsed, manifest("0.4.0"));
        // Any of the embedded keys will do (rotation)
        let other = TestKey::new();
        assert!(verify(&body, &key.sign(&body), &[other.public(), key.public()]).is_ok());
    }

    #[test]
    fn bad_signatures_and_wrong_keys_are_refused() {
        let key = TestKey::new();
        let body = serde_json::to_vec(&manifest("0.4.0")).unwrap();
        let signature = key.sign(&body);
        // A changed body
        let mut tampered = body.clone();
        let at = tampered.len() - 3;
        tampered[at] ^= 1;
        assert_eq!(
            verify(&tampered, &signature, &[key.public()]),
            Err(Rejected::BadSignature)
        );
        // Another key
        assert_eq!(
            verify(&body, &signature, &[TestKey::new().public()]),
            Err(Rejected::BadSignature)
        );
        // Not a signature
        assert_eq!(
            verify(&body, "hello", &[key.public()]),
            Err(Rejected::BadSignature)
        );
        // No key in this build
        assert_eq!(verify(&body, &signature, &[]), Err(Rejected::NoKeys));
    }

    #[test]
    fn signed_but_malformed_manifests_are_refused() {
        let key = TestKey::new();
        for body in [
            &b"not json"[..],
            br#"{"schema":2,"version":"1.0.0","assets":{}}"#,
            br#"{"schema":1,"version":"one","assets":{}}"#,
        ] {
            let result = verify(body, &key.sign(body), &[key.public()]);
            assert!(matches!(result, Err(Rejected::Malformed(_))), "{result:?}");
        }
        // Unknown fields are fine
        let body = br#"{"schema":1,"version":"1.0.0","assets":{},"future":true}"#;
        assert!(verify(body, &key.sign(body), &[key.public()]).is_ok());
    }

    #[test]
    fn version_rules() {
        let running = v("0.3.0");
        let m = manifest("0.4.0");
        let release = evaluate(&m, &v("0.4.0"), &policy(&running))
            .unwrap()
            .unwrap();
        assert_eq!(release.version, v("0.4.0"));
        assert_eq!(release.asset.size, 1000);

        // The same version: nothing to do
        assert_eq!(
            evaluate(&manifest("0.3.0"), &v("0.3.0"), &policy(&running)),
            Ok(None)
        );
        // Older than running
        assert!(matches!(
            evaluate(&manifest("0.2.9"), &v("0.2.9"), &policy(&running)),
            Err(Rejected::NotNewer { .. })
        ));
        // Newer than running but older than what was seen: a replay
        let seen = v("0.5.0");
        let p = Policy {
            highest_seen: Some(&seen),
            ..policy(&running)
        };
        assert!(matches!(
            evaluate(&m, &v("0.4.0"), &p),
            Err(Rejected::Replayed { .. })
        ));
        // Rolled back from
        let skip = [v("0.4.0")];
        let p = Policy {
            skip: &skip,
            ..policy(&running)
        };
        assert_eq!(
            evaluate(&m, &v("0.4.0"), &p),
            Err(Rejected::Skipped(v("0.4.0")))
        );
        // Marked bad
        let p = Policy {
            bad: &skip,
            ..policy(&running)
        };
        assert_eq!(
            evaluate(&m, &v("0.4.0"), &p),
            Err(Rejected::Bad(v("0.4.0")))
        );
        // Pre-releases order below their release
        assert!(matches!(
            evaluate(&manifest("0.3.0-rc.1"), &v("0.3.0-rc.1"), &policy(&running)),
            Err(Rejected::NotNewer { .. })
        ));
    }

    #[test]
    fn a_pin_allows_exactly_that_version() {
        let running = v("0.5.0");
        let pin = v("0.4.0");
        let p = Policy {
            pin: Some(&pin),
            highest_seen: Some(&running),
            ..policy(&running)
        };
        // Down to the pin, even below highest_seen
        assert_eq!(
            evaluate(&manifest("0.4.0"), &v("0.4.0"), &p)
                .unwrap()
                .unwrap()
                .version,
            pin
        );
        assert!(matches!(
            evaluate(&manifest("0.6.0"), &v("0.6.0"), &p),
            Err(Rejected::NotPinned { .. })
        ));
        let at_pin = v("0.4.0");
        let p = Policy {
            running: &at_pin,
            ..p
        };
        assert_eq!(evaluate(&manifest("0.4.0"), &v("0.4.0"), &p), Ok(None));
    }

    #[test]
    fn assets_must_exist_live_under_the_prefix_and_fit() {
        let running = v("0.3.0");
        let p = policy(&running);
        let other = Policy {
            target: "x86_64-unknown-linux-musl",
            ..policy(&running)
        };
        assert_eq!(
            evaluate(&manifest("0.4.0"), &v("0.4.0"), &other),
            Err(Rejected::NoAsset("x86_64-unknown-linux-musl".into()))
        );
        for url in [
            "https://evil.example/capy.tar.gz",
            "https://github.com/musicq/capy-cli-fork/releases/download/v0.4.0/x.tar.gz",
            "https://github.com/musicq/capy-cli/releases/download/../../other/x.tar.gz",
            "http://github.com/musicq/capy-cli/releases/download/v0.4.0/x.tar.gz",
        ] {
            let mut m = manifest("0.4.0");
            m.assets.get_mut(TARGET).unwrap().url = url.into();
            assert_eq!(
                evaluate(&m, &v("0.4.0"), &p),
                Err(Rejected::UrlPrefix(url.into())),
                "{url}"
            );
        }
        let mut m = manifest("0.4.0");
        m.assets.get_mut(TARGET).unwrap().size = MAX_ARCHIVE_BYTES + 1;
        assert_eq!(
            evaluate(&m, &v("0.4.0"), &p),
            Err(Rejected::TooLarge {
                limit: MAX_ARCHIVE_BYTES
            })
        );
        let mut m = manifest("0.4.0");
        m.assets.get_mut(TARGET).unwrap().sha256 = "xyz".into();
        assert!(matches!(
            evaluate(&m, &v("0.4.0"), &p),
            Err(Rejected::Malformed(_))
        ));
    }
}

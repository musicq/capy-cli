//! The public keys a release manifest must be signed with.
//!
//! The keys live in `release.pub` next to this file so the release tooling (`examples/release_manifest.rs`)
//! reads the same list the binary trusts: a release signed with any other key would be refused by every client,
//! and CI checks that before it uploads anything. One or two keys: two allow rotation (section 7.3 of
//! docs/design/daemon.md)

use minisign_verify::PublicKey;

const RELEASE_KEYS: &str = include_str!("release.pub");

/// The keys compiled into this binary. Empty until the owner adds the release key (docs/release.md)
pub fn release_keys() -> Vec<PublicKey> {
    parse(RELEASE_KEYS)
}

/// One key per line, as minisign's base64 public key (the second line of a `.pub` file). Blank lines,
/// `#` comments and `untrusted comment:` lines are skipped, so a whole `.pub` file can be pasted in.
/// A line that isn't a key is skipped too: a typo must not stop capy from starting, and a missing key
/// only means updates are refused
pub fn parse(text: &str) -> Vec<PublicKey> {
    text.lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty() && !line.starts_with('#') && !line.starts_with("untrusted comment:")
        })
        .filter_map(|line| PublicKey::from_base64(line).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_read_from_bare_lines_and_pub_files() {
        let key = crate::update::tests::TestKey::new();
        let base64 = key.public_base64();
        assert_eq!(parse(&base64).len(), 1);
        let file = format!("# release key\n\nuntrusted comment: minisign public key\n{base64}\n");
        assert_eq!(parse(&file).len(), 1);
        let rotation = format!(
            "{base64}\n{}\n",
            crate::update::tests::TestKey::new().public_base64()
        );
        assert_eq!(parse(&rotation).len(), 2);
        assert!(parse("not a key\n# comment\n").is_empty());
    }

    #[test]
    fn the_shipped_file_parses() {
        // No release key yet (docs/release.md); once there is one, this keeps a broken line from shipping
        let lines = RELEASE_KEYS
            .lines()
            .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with('#'))
            .count();
        assert_eq!(release_keys().len(), lines);
    }
}

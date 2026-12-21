//! The names MCP tools get in the model's tool list: `mcp__<server>__<tool>`.
//!
//! Anthropic accepts `^[a-zA-Z0-9_-]{1,128}$` and OpenAI `^[a-zA-Z0-9_-]{1,64}$`, so anything else becomes `_`
//! and names stay within 64 characters. A cut name ends in a hash of the full one so two long names that share
//! a prefix still differ. The UI maps the name back to `server/tool`, so nothing has to parse it

pub const PREFIX: &str = "mcp__";
pub const MAX_LEN: usize = 64;

/// The name for a tool, before resolving clashes with names already taken
pub fn exposed(server: &str, tool: &str) -> String {
    let name = format!("{PREFIX}{}__{}", sanitize(server), sanitize(tool));
    if name.len() <= MAX_LEN {
        return name;
    }
    let hash = fnv1a(format!("{server}\0{tool}").as_bytes());
    // All ASCII after sanitize, so any byte index is a char boundary
    format!("{}_{:08x}", &name[..MAX_LEN - 9], hash as u32)
}

/// Make the name unique among the taken ones with a `_2`, `_3`... suffix, still within the limit.
/// Clashes are rare: `a.b` and `a_b` sanitize the same, as do server `a__b` + tool `c` and server `a` + tool `b__c`
pub fn unique(name: String, taken: impl Fn(&str) -> bool) -> String {
    if !taken(&name) {
        return name;
    }
    (2..)
        .map(|n| {
            let suffix = format!("_{n}");
            let keep = name.len().min(MAX_LEN - suffix.len());
            format!("{}{suffix}", &name[..keep])
        })
        .find(|candidate| !taken(candidate))
        .expect("an unused suffix")
}

fn sanitize(part: &str) -> String {
    let out: String = part
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if out.is_empty() { "_".into() } else { out }
}

/// Stable across builds and Rust versions, unlike std's DefaultHasher
fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn valid(name: &str) -> bool {
        (1..=MAX_LEN).contains(&name.len())
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
    }

    #[test]
    fn plain_names_are_kept() {
        assert_eq!(
            exposed("github", "create_issue"),
            "mcp__github__create_issue"
        );
        assert_eq!(exposed("my-docs", "search-2"), "mcp__my-docs__search-2");
    }

    #[test]
    fn other_characters_become_underscores() {
        assert_eq!(exposed("fs", "read.file"), "mcp__fs__read_file");
        assert_eq!(exposed("fs", "überprüfen"), "mcp__fs___berpr_fen");
        assert_eq!(exposed("fs", ""), "mcp__fs___");
        assert!(valid(&exposed("fs", "a b/c:d")));
    }

    #[test]
    fn long_names_are_cut_with_a_hash() {
        let long = "a".repeat(100);
        let one = exposed("server", &long);
        let two = exposed("server", &format!("{long}b"));
        assert!(valid(&one) && valid(&two), "{one} {two}");
        assert_eq!(one.len(), MAX_LEN);
        assert_ne!(one, two);
        assert!(one.starts_with("mcp__server__aaaa"));
        // Same input, same name: the list stays stable between runs
        assert_eq!(one, exposed("server", &long));
        // Multibyte input can't split a character
        assert!(valid(&exposed("s", &"ü".repeat(80))));
    }

    #[test]
    fn clashes_get_a_suffix() {
        let taken = ["mcp__a__b_c".to_string(), "mcp__a__b_c_2".to_string()];
        let is_taken = |name: &str| taken.iter().any(|t| t == name);
        assert_eq!(unique(exposed("a", "b.c"), is_taken), "mcp__a__b_c_3");
        assert_eq!(unique(exposed("a", "d"), is_taken), "mcp__a__d");
        let long = exposed("s", &"x".repeat(100));
        let cut = unique(long.clone(), |name| name == long);
        assert!(valid(&cut) && cut.ends_with("_2") && cut != long, "{cut}");
    }
}

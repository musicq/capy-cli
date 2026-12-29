//! Which variables of the user's environment commands don't get (docs/design/sandbox.md, section 5).

use std::ffi::OsString;

/// Whole words between `_`, so that `TOKENIZERS_PARALLELISM` stays
const WORDS: &[&str] = &[
    "KEY",
    "KEYS",
    "TOKEN",
    "TOKENS",
    "SECRET",
    "SECRETS",
    "PASSWORD",
    "PASSWD",
    "PASSPHRASE",
    "CREDENTIAL",
    "CREDENTIALS",
];
/// Words that people write together with the one before, as in `PGPASSWORD`
const ENDINGS: &[&str] = &["PASSWORD", "PASSWD", "APIKEY", "TOKEN", "SECRET"];
/// The way to the keys of the ssh agent
pub const SSH_AGENT: &str = "SSH_AUTH_SOCK";

/// Takes this process's environment out of the memory where it was started with it. The system shows that memory to every
/// other process of the user (`sysctl` on macOS, `/proc` on Linux), and on macOS the sandbox isn't even asked: commands
/// would find there what `hidden` keeps from them.
///
/// Must be the first thing that `main` does, before there is a second thread
#[cfg(unix)]
pub fn conceal() {
    use std::ffi::{CStr, c_char};

    unsafe extern "C" {
        static mut environ: *mut *mut c_char;
    }
    // SAFETY: no other thread runs yet, so nobody reads or changes the environment meanwhile. `environ` is a list of
    // C strings that ends with a null; each entry points to a copy that is never freed before its old bytes are blanked
    unsafe {
        let mut entry = environ;
        while !entry.is_null() && !(*entry).is_null() {
            let old = *entry;
            let copy = CStr::from_ptr(old).to_owned();
            let len = copy.as_bytes().len();
            *entry = copy.into_raw();
            for at in 0..len {
                old.add(at).write_volatile(0);
            }
            entry = entry.add(1);
        }
    }
}

/// The names of the variables to leave out. `own`: those of the keys capy itself uses
pub fn hidden(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
    own: &[String],
    open: impl Fn(&str) -> bool,
) -> Vec<String> {
    let mut names: Vec<String> = vars
        .into_iter()
        .filter_map(|(name, value)| {
            let name = name.to_str()?;
            let secret = name == SSH_AGENT
                || own.iter().any(|own| own == name)
                || is_secret_name(name)
                || has_password(&value.to_string_lossy());
            (secret && !open(name)).then(|| name.to_string())
        })
        .collect();
    names.sort_unstable();
    names
}

pub fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_uppercase();
    name.split('_')
        .any(|word| WORDS.contains(&word) || ENDINGS.iter().any(|ending| word.ends_with(ending)))
}

/// `postgres://me:secret@host/db`
pub fn has_password(value: &str) -> bool {
    value.match_indices("://").any(|(at, _)| {
        let rest = &value[at + 3..];
        let end = rest.find(['/', '?', '#', ' ']).unwrap_or(rest.len());
        rest[..end]
            .rsplit_once('@')
            .and_then(|(user, _)| user.split_once(':'))
            .is_some_and(|(_, password)| !password.is_empty())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_secrets_by_whole_words_and_by_value() {
        let vars = [
            ("STRIPE_TEST_KEY", "x"),
            ("GITHUB_TOKEN", "x"),
            ("npm_config_token", "x"),
            ("AWS_SECRET_ACCESS_KEY", "x"),
            ("PGPASSWORD", "x"),
            ("GOOGLE_APPLICATION_CREDENTIALS", "/x"),
            ("DATABASE_URL", "postgres://me:secret@host/db"),
            ("CACHE", "a redis://:pw@localhost:6379"),
            ("LLM", "x"),
            ("SSH_AUTH_SOCK", "/tmp/s"),
            ("TOKENIZERS_PARALLELISM", "true"),
            ("KEYBOARD", "us"),
            ("MONKEY", "1"),
            ("HOMEPAGE", "https://example.org/a:b@c"),
            ("REPO", "ssh://git@example.org/x"),
            ("TIME", "12:30"),
            ("PATH", "/bin"),
        ];
        let vars = || vars.map(|(name, value)| (name.into(), value.into()));
        let own = ["LLM".to_string()];
        let expected = [
            "AWS_SECRET_ACCESS_KEY",
            "CACHE",
            "DATABASE_URL",
            "GITHUB_TOKEN",
            "GOOGLE_APPLICATION_CREDENTIALS",
            "LLM",
            "PGPASSWORD",
            "SSH_AUTH_SOCK",
            "STRIPE_TEST_KEY",
            "npm_config_token",
        ];
        assert_eq!(hidden(vars(), &own, |_| false), expected);
        let open = |name: &str| name == "LLM" || name == "STRIPE_TEST_KEY";
        let hidden = hidden(vars(), &own, open);
        assert_eq!(hidden.len(), expected.len() - 2);
    }
}

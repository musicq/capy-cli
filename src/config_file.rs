//! `~/.capy/config.toml` as a file: what every part of capy goes through that has settings there.
//!
//! The parts are the models (llm/config.rs), the MCP servers (mcp/config.rs) and the updates (update/mod.rs). Each takes
//! its own settings out of the file. What they share is here: which settings there are at all ([`SETTINGS`]), so that one
//! capy doesn't know costs nothing but itself, and in which line a setting is.
//!
//! Names of settings are shown, values never: one can be a key.

use std::path::Path;

use serde::de::DeserializeOwned;
use toml::Spanned;
use toml::de::{DeTable, DeValue, ValueDeserializer};

/// The names that a part of the file can have
enum Known {
    /// A value. Also a table with names of the user's own, like `env`
    Value,
    /// A table with these settings
    Table(&'static [(&'static str, Known)]),
    /// A table of tables that the user names, like `[providers.NAME]`
    Named(&'static Known),
    /// `[[models]]`
    List(&'static Known),
}

use Known::{List, Named, Table, Value};

/// Every setting there is. The structs that take them have to refuse others: with that, a test finds a name that is only
/// here (`reads_all`)
const SETTINGS: Known = Table(&[
    ("model", Value),
    ("effort", Value),
    (
        "providers",
        Named(&Table(&[
            ("base_url", Value),
            ("api_key", Value),
            ("api_key_env", Value),
        ])),
    ),
    (
        "models",
        List(&Table(&[
            ("provider", Value),
            ("id", Value),
            ("like", Value),
            ("api", Value),
            ("base_url", Value),
            ("api_key_env", Value),
            ("max_tokens", Value),
            ("context_window", Value),
            ("effort", Value),
            ("vision", Value),
            (
                "price",
                Table(&[
                    ("input", Value),
                    ("output", Value),
                    ("cache_read", Value),
                    ("cache_write", Value),
                ]),
            ),
        ])),
    ),
    (
        "mcp_servers",
        Named(&Table(&[
            ("command", Value),
            ("args", Value),
            ("env", Value),
            ("env_vars", Value),
            ("cwd", Value),
            ("url", Value),
            ("headers", Value),
            ("bearer_token_env", Value),
            ("enabled", Value),
            ("approval", Value),
            ("startup_timeout_sec", Value),
            ("tool_timeout_sec", Value),
        ])),
    ),
    (
        "update",
        Table(&[
            ("mode", Value),
            ("check_interval_hours", Value),
            ("pin", Value),
        ]),
    ),
    ("skills", Table(&[("external", Value)])),
    (
        "threads",
        Table(&[("keep_days", Value), ("persist", Value)]),
    ),
    (
        "daemon",
        Table(&[("enabled", Value), ("follow_updates", Value)]),
    ),
    ("compaction", Table(&[("auto", Value), ("at", Value)])),
]);

/// How many unknown settings are named
const NAMED: usize = 5;
/// A longer name may be something else: a key in the wrong place
const LONGEST_NAME: usize = 40;

/// The file without the settings that capy doesn't know
pub struct ConfigFile<'a> {
    text: &'a str,
    /// Knows where in the text everything is
    root: DeValue<'a>,
    unknown: Vec<Unknown>,
}

/// A setting that capy doesn't know
struct Unknown {
    /// `compaction`, `att`
    path: Vec<String>,
    /// Where in the text its name is
    at: usize,
    /// The one that was probably meant
    meant: Option<&'static str>,
}

impl<'a> ConfigFile<'a> {
    pub fn parse(text: &'a str) -> Result<Self, toml::de::Error> {
        let mut root = DeValue::Table(DeTable::parse(text)?.into_inner());
        let mut unknown = Vec::new();
        sweep(&mut root, &SETTINGS, &mut Vec::new(), &mut unknown);
        // A table is sorted by name
        unknown.sort_by_key(|unknown| unknown.at);
        Ok(Self {
            text,
            root,
            unknown,
        })
    }

    /// The settings as `T`: the whole file, or what a part of capy wants of it
    pub fn read<T: DeserializeOwned>(&self) -> Result<T, toml::de::Error> {
        // The deserializer uses up what it reads, and the next part of capy wants it too
        T::deserialize(ValueDeserializer::from(Spanned::new(
            0..0,
            self.root.clone(),
        )))
    }

    /// The settings that were left out, in one line. None: capy knows them all
    pub fn unknown(&self) -> Option<String> {
        let place = |unknown: &Unknown| format!("line {}", line(self.text, unknown.at));
        let meant = |unknown: &Unknown| {
            let meant = unknown.meant.map(|name| format!(", did you mean {name}?"));
            meant.unwrap_or_default()
        };
        if let [one] = &self.unknown[..] {
            let what = match shown(&one.path) {
                Some(name) => format!("unknown setting {name}"),
                None => "a setting capy doesn't know".to_string(),
            };
            return Some(format!("{what} ({}){}", place(one), meant(one)));
        }
        let named = self.unknown.iter().take(NAMED).map(|unknown| {
            let name = shown(&unknown.path).unwrap_or("a setting".into());
            format!("{name} ({}{})", place(unknown), meant(unknown))
        });
        let named = named.collect::<Vec<_>>().join(", ");
        match self.unknown.len() {
            0 => None,
            all if all > NAMED => Some(format!(
                "unknown settings: {named} and {} more",
                all - NAMED
            )),
            _ => Some(format!("unknown settings: {named}")),
        }
    }
}

/// Take everything that isn't `known` out of the value. One of another type than it should be stays: reading it finds that
/// mistake
fn sweep(value: &mut DeValue, known: &Known, path: &mut Vec<String>, unknown: &mut Vec<Unknown>) {
    match (known, value) {
        (Table(settings), DeValue::Table(table)) => {
            let mut strange = Vec::new();
            for (key, value) in table.iter_mut() {
                let name = key.get_ref().to_string();
                path.push(name.clone());
                match settings.iter().find(|(known, _)| *known == name) {
                    Some((_, known)) => sweep(value.get_mut(), known, path, unknown),
                    None => {
                        unknown.push(Unknown {
                            path: path.clone(),
                            at: key.span().start,
                            meant: nearest(&name, settings.iter().map(|(known, _)| *known)),
                        });
                        strange.push(name);
                    }
                }
                path.pop();
            }
            // Not in the loop: the table can't change while something walks through it
            for name in strange {
                table.remove(name.as_str());
            }
        }
        (Named(each), DeValue::Table(table)) => {
            for (key, value) in table.iter_mut() {
                path.push(key.get_ref().to_string());
                sweep(value.get_mut(), each, path, unknown);
                path.pop();
            }
        }
        (List(each), DeValue::Array(list)) => {
            for value in list.iter_mut() {
                sweep(value.get_mut(), each, path, unknown);
            }
        }
        _ => {}
    }
}

/// The name of a setting as it can be shown. None: it may be more than a name
fn shown(path: &[String]) -> Option<String> {
    let letters = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
    let plain = |name: &String| name.len() <= LONGEST_NAME && name.chars().all(letters);
    path.iter().all(plain).then(|| path.join("."))
}

/// The file's own name in messages
pub fn shown_path(path: Option<&Path>) -> String {
    let home = std::env::var_os("HOME");
    path.map_or_else(
        || "~/.capy/config.toml".into(),
        |path| crate::ui::tilde(path, home.as_deref().map(Path::new)),
    )
}

/// The line of a place in the text, counted from 1
pub fn line(text: &str, at: usize) -> usize {
    let before = &text.as_bytes()[..at.min(text.len())];
    before.iter().filter(|&&byte| byte == b'\n').count() + 1
}

/// The known name that this one is probably a mistyped form of
pub fn nearest<'n>(name: &str, known: impl Iterator<Item = &'n str>) -> Option<&'n str> {
    let distance = |known: &&str| strsim::osa_distance(name, known);
    let nearest = known.min_by_key(distance)?;
    // One slip for each three letters
    (distance(&nearest) <= (name.len() / 3).max(1)).then_some(nearest)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// That `T` knows every setting in this part of the file. Empty: the settings that aren't in one
    pub fn reads_all<T: DeserializeOwned>(section: &str) {
        let Table(settings) = &SETTINGS else {
            unreachable!()
        };
        let mut count = 0;
        for (name, known) in settings.iter() {
            if *name != section && !section.is_empty() {
                continue;
            }
            // No setting is a date, so reading one fails, but not over its name
            for value in with_a_date(known) {
                let text = format!("{name} = {value}");
                let file = ConfigFile::parse(&text).unwrap();
                assert_eq!(file.unknown(), None);
                if let Err(error) = file.read::<T>() {
                    let said = error.message();
                    assert!(!said.starts_with("unknown field"), "{text}: {said}");
                }
                count += 1;
            }
        }
        assert!(count > 0);
    }

    /// Each setting in it, alone, as TOML
    fn with_a_date(known: &Known) -> Vec<String> {
        let each = |inner: &Known, from: &str, to: &str| {
            let values = with_a_date(inner).into_iter();
            values.map(|value| format!("{from}{value}{to}")).collect()
        };
        match known {
            Value => vec!["2026-12-29".into()],
            Table(settings) => {
                let one = |(name, known): &(&str, Known)| -> Vec<String> {
                    each(known, &format!("{{ {name} = "), " }")
                };
                settings.iter().flat_map(one).collect()
            }
            Named(known) => each(known, "{ x = ", " }"),
            List(known) => each(known, "[", "]"),
        }
    }

    fn unknown(text: &str) -> Option<String> {
        ConfigFile::parse(text).unwrap().unknown()
    }

    #[test]
    fn an_unknown_setting_is_named_with_its_line_wherever_it_is() {
        for (text, says) in [
            ("model = 'x'\nfoo = 1", "unknown setting foo (line 2)"),
            (
                "[compaction]\n# mine\natt = 60",
                "unknown setting compaction.att (line 3), did you mean at?",
            ),
            (
                "compaction = { auto = true, zone = 1 }",
                "unknown setting compaction.zone (line 1)",
            ),
            (
                "[providers.x]\nbase_ulr = 'SECRET'",
                "unknown setting providers.x.base_ulr (line 2), did you mean base_url?",
            ),
            (
                "[[models]]\nid = 'a'\n[[models]]\nid = 'b'\nvisoin = true",
                "unknown setting models.visoin (line 5), did you mean vision?",
            ),
            (
                "[[models]]\nprice = { input = 1, outputs = 2 }",
                "unknown setting models.price.outputs (line 2), did you mean output?",
            ),
            (
                "[mcp_servers.a]\ncomand = 'SECRET'",
                "unknown setting mcp_servers.a.comand (line 2), did you mean command?",
            ),
            (
                "[update]\nmodes = 'auto'",
                "unknown setting update.modes (line 2), did you mean mode?",
            ),
            // The section counts once, whatever is in it
            (
                "[sandbox.a]\nx = 1\n[sandbox.b]\ny = 2",
                "unknown setting sandbox (line 1)",
            ),
        ] {
            assert_eq!(unknown(text).as_deref(), Some(says));
        }
        // Names of the user's own
        let own = "[mcp_servers.a]\nenv = { ANY = 'x' }\nheaders = { any = 'x' }\n[providers.any]";
        assert_eq!(unknown(own), None);
    }

    #[test]
    fn several_unknown_settings_are_one_line_in_the_order_of_the_file() {
        assert_eq!(
            unknown("zz = 1\nefort = 'low'\n[threads]\nkeep = 3").unwrap(),
            "unknown settings: zz (line 1), efort (line 2, did you mean effort?), threads.keep (line 4)"
        );
        let many: String = (1..=8).map(|i| format!("setting{i} = 1\n")).collect();
        let said = unknown(&many).unwrap();
        assert!(said.ends_with("setting5 (line 5) and 3 more"), "{said}");
    }

    #[test]
    fn a_name_that_may_be_a_secret_is_not_shown() {
        let long = "a".repeat(41);
        for name in [&long, "\"SECRET key\"", "\"sk/SECRET\""] {
            let said = unknown(&format!("model = 'x'\n{name} = 1")).unwrap();
            assert_eq!(said, "a setting capy doesn't know (line 2)");
            let two = unknown(&format!("[threads]\nfoo = 1\n{name} = 1")).unwrap();
            assert_eq!(
                two,
                "unknown settings: threads.foo (line 2), a setting (line 3)"
            );
            // Nor as a part of the way to another one
            let inner = unknown(&format!("[providers.{name}]\nfoo = 1")).unwrap();
            assert_eq!(inner, "a setting capy doesn't know (line 2)");
        }
    }

    #[test]
    fn the_rest_of_the_file_is_read_without_the_unknown_settings() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Threads {
            keep_days: u32,
        }
        #[derive(serde::Deserialize)]
        struct Wanted {
            threads: Threads,
        }
        let file = ConfigFile::parse("foo = 1\n[threads]\nkeep = 1\nkeep_days = 7").unwrap();
        // As often as somebody wants it
        for _ in 0..2 {
            assert_eq!(file.read::<Wanted>().unwrap().threads.keep_days, 7);
        }
    }

    #[test]
    fn only_a_near_name_is_suggested() {
        let known = ["update", "attach", "threads"];
        let nearest = |name| nearest(name, known.into_iter());
        assert_eq!(nearest("thread"), Some("threads"));
        assert_eq!(nearest("atach"), Some("attach"));
        assert_eq!(nearest("udpate"), Some("update"));
        assert_eq!(nearest("fix"), None);
        assert_eq!(nearest("attachments"), None);
        assert_eq!(nearest(""), None);
    }

    #[test]
    fn everything_in_the_documentation_is_known() {
        let blocks = include_str!("../CONFIG.md").split("```toml\n").skip(1);
        let mut count = 0;
        for block in blocks {
            let block = block.split("```").next().unwrap();
            // What is commented out can be a setting too
            let line = |line: &str| match line.strip_prefix("# ") {
                Some(setting) if setting.contains(" = ") => setting.to_string(),
                _ => line.to_string(),
            };
            let text: Vec<String> = block.lines().map(line).collect();
            assert_eq!(unknown(&text.join("\n")), None, "{block}");
            count += 1;
        }
        assert!(count > 6, "{count}");
    }
}

//! What to do when a model has no key: where to get one, and which model has one already. The start screen says it
//! before anybody has typed (ui/messages/layout.rs), and an error says the same in a few sentences.

use std::fmt;

use super::config::{REGISTRY, Registry};
use super::model::{Api, DEFAULT_MODELS, Model, builtins};

/// Where the providers hand out keys
fn key_page(provider: &str) -> Option<&'static str> {
    match provider {
        "deepseek" => Some("platform.deepseek.com/api_keys"),
        "anthropic" => Some("platform.claude.com/settings/keys"),
        _ => None,
    }
}

/// A variable that capy looks for a key in
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Variable {
    pub name: String,
    /// Where to get such a key. None: capy doesn't know this service
    pub page: Option<&'static str>,
}

/// A model without a key, and the ways out
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoKey {
    /// The model that has none
    pub model: String,
    /// One of these has to be set. More than one when nobody has chosen a model: then the key decides it
    pub variables: Vec<Variable>,
    /// A model that has a key
    pub works: Option<String>,
    /// A Claude model, when `ant` is installed: signed in with that, it needs no key
    pub ant: Option<&'static str>,
    /// The config file, which can have a key too
    pub config: String,
}

impl fmt::Display for Variable {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.name)?;
        match self.page {
            Some(page) => write!(f, " (from {page})"),
            None => Ok(()),
        }
    }
}

/// The error of a message that couldn't be sent
impl fmt::Display for NoKey {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let variables: Vec<String> = self.variables.iter().map(Variable::to_string).collect();
        let (model, variables) = (&self.model, variables.join(" or "));
        write!(f, "no API key for {model}. ")?;
        if let Some(works) = &self.works {
            write!(f, "{works} works now: capy found a key for it. Or set ")?;
        } else if let Some(claude) = self.ant {
            write!(f, "{claude} needs none after `ant auth login`. Or set ")?;
        } else {
            f.write_str("Set ")?;
        }
        let config = &self.config;
        write!(
            f,
            "{variables}, then start capy again. A key can also be in {config}"
        )
    }
}

impl Model {
    /// The same for a model of this process, with the keys that it has
    pub fn no_key(&self) -> NoKey {
        REGISTRY.no_key(self, |model| model.key_source().is_some())
    }
}

impl Registry {
    /// What to do about `model`, which has no key. `works`: whether a model has one, in the process that would use it
    pub fn no_key(&self, model: &Model, works: impl Fn(&Model) -> bool) -> NoKey {
        let defaults = || DEFAULT_MODELS.iter().filter_map(|name| self.find(name));
        // With a model that somebody chose, a key for another one would change nothing
        let wanted: Vec<&Model> = match self.is_default(model) {
            true => defaults().collect(),
            false => vec![model],
        };
        // The test provider needs no key, but it's no way out either
        let real = |model: &&Model| model.api != Api::Scripted;
        let mut found = defaults()
            .chain(&self.models)
            .filter(real)
            .filter(|model| works(model));
        let claude = DEFAULT_MODELS.into_iter().find(|name| {
            let model = self.find(name);
            model.is_some_and(Model::can_use_ant)
        });
        NoKey {
            model: model.name(),
            variables: wanted.into_iter().filter_map(variable).collect(),
            works: found.next().map(Model::name),
            ant: claude,
            config: self.path().to_string(),
        }
    }
}

/// Where a provider's key is, for `capy doctor`
#[derive(Debug, PartialEq, Eq)]
pub struct KeyInUse {
    pub provider: String,
    /// As `/config` says it. None: there is none
    pub source: Option<String>,
    /// Where one could be
    pub variables: Vec<String>,
    /// Signed in with `ant`, it needs none
    pub ant: bool,
    /// capy starts with a model of this one
    pub starts: bool,
}

impl Registry {
    /// Of the provider that capy starts with, of those that the config adds, and of all that have a key. The first is
    /// the first
    pub fn keys_in_use(&self) -> Vec<KeyInUse> {
        let has_key = |model: &Model| model.key_source().is_some();
        let builtins = builtins();
        let mut found: Vec<KeyInUse> = Vec::new();
        for (n, model) in std::iter::once(self.startup())
            .chain(&self.models)
            .enumerate()
        {
            let source = model.key_source();
            let added = !builtins.iter().any(|b| b.provider == model.provider);
            let same = |key: &KeyInUse| key.provider == model.provider && key.source == source;
            if found.iter().any(same) || (n > 0 && source.is_none() && !added) {
                continue;
            }
            let variables = match n {
                0 => self.no_key(model, has_key).variables,
                _ => variable(model).into_iter().collect(),
            };
            found.push(KeyInUse {
                provider: model.provider.clone(),
                source,
                variables: variables.into_iter().map(|v| v.name).collect(),
                ant: model.can_use_ant(),
                starts: n == 0,
            });
        }
        found
    }
}

fn variable(model: &Model) -> Option<Variable> {
    // A proxy has keys of its own
    let known =
        |other: &Model| other.provider == model.provider && other.base_url == model.base_url;
    let original = builtins().iter().any(known);
    Some(Variable {
        name: model.env_names().next()?.to_string(),
        page: key_page(&model.provider).filter(|_| original),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn registry(config: &str) -> Registry {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, config).unwrap();
        Registry::load(Some(&path))
    }

    fn names(no_key: &NoKey) -> Vec<&str> {
        no_key.variables.iter().map(|v| v.name.as_str()).collect()
    }

    #[test]
    fn who_has_chosen_nothing_can_set_any_key_and_others_the_one_of_their_model() {
        let none = |_: &Model| false;
        let new = registry("");
        let no_key = new.no_key(new.startup(), none);
        assert_eq!(names(&no_key), ["DEEPSEEK_API_KEY", "ANTHROPIC_API_KEY"]);
        assert_eq!(
            no_key.variables[1].page,
            Some("platform.claude.com/settings/keys")
        );
        assert_eq!(no_key.works, None);
        // Picked with /model meanwhile
        let pro = new.find("deepseek/deepseek-v4-pro").unwrap();
        assert_eq!(names(&new.no_key(pro, none)), ["DEEPSEEK_API_KEY"]);

        let chosen = registry(
            "model = 'x/y'\n[providers.anthropic]\napi_key_env = 'MINE'\n[providers.deepseek]\n\
             base_url = 'https://proxy.example'\n[[models]]\nprovider = 'x'\nid = 'y'\napi = 'openai'\n\
             base_url = 'https://x.example'\napi_key_env = 'X_KEY'",
        );
        let no_key = chosen.no_key(chosen.startup(), none);
        assert_eq!(names(&no_key), ["X_KEY"]);
        assert_eq!(no_key.variables[0].page, None);
        let claude = chosen.find("anthropic/claude-opus-5-6").unwrap();
        assert_eq!(names(&chosen.no_key(claude, none)), ["MINE"]);
        // The page of the service itself has no keys for a proxy
        let proxied = chosen.find("deepseek/deepseek-flash").unwrap();
        assert_eq!(chosen.no_key(proxied, none).variables[0].page, None);
    }

    #[test]
    fn the_keys_in_use_are_of_the_first_model_and_of_what_the_config_adds() {
        let registry = registry(
            "model = 'x/y'\n[providers.x]\nbase_url = 'https://x.example'\napi_key = 'k'\n\
             [[models]]\nprovider = 'z'\nid = 'y'\napi = 'openai'\nbase_url = 'https://z.example'\n\
             api_key_env = 'CAPY_TEST_NOT_SET'\n[[models]]\nprovider = 'x'\nid = 'y'\napi = 'openai'",
        );
        // A developer's own keys would add the providers that they are for
        let mut keys = registry.keys_in_use();
        keys.retain(|key| !["deepseek", "anthropic"].contains(&key.provider.as_str()));
        let [x, z] = &keys[..] else {
            panic!("{keys:?}");
        };
        assert_eq!((x.provider.as_str(), x.starts), ("x", true));
        assert_eq!(x.source.as_deref(), Some("config file"));
        assert_eq!((z.provider.as_str(), z.starts), ("z", false));
        assert_eq!(z.source, None);
        assert_eq!(z.variables, ["CAPY_TEST_NOT_SET"]);
    }

    #[test]
    fn an_error_says_what_to_do() {
        let registry = registry("model = 'deepseek/deepseek-flash'");
        let mut no_key = registry.no_key(registry.startup(), |_| false);
        no_key.config = "~/.capy/config.toml".into();
        no_key.ant = None;
        let set = "et DEEPSEEK_API_KEY (from platform.deepseek.com/api_keys), then start capy again. \
                   A key can also be in ~/.capy/config.toml";
        let model = "no API key for deepseek/deepseek-flash.";
        assert_eq!(no_key.to_string(), format!("{model} S{set}"));
        no_key.ant = Some("anthropic/claude-opus-5-6");
        assert_eq!(
            no_key.to_string(),
            format!(
                "{model} anthropic/claude-opus-5-6 needs none after `ant auth login`. Or s{set}"
            )
        );
        no_key.works = Some("x/y".into());
        assert_eq!(
            no_key.to_string(),
            format!("{model} x/y works now: capy found a key for it. Or s{set}")
        );
    }

    #[test]
    fn a_model_that_has_a_key_is_named_and_the_default_ones_first() {
        let registry = registry("model = 'deepseek/deepseek-v4-pro'");
        let model = registry.startup();
        let works = |works: fn(&Model) -> bool| registry.no_key(model, works).works;
        let claude = works(|model| model.provider == "anthropic");
        assert_eq!(claude.as_deref(), Some("anthropic/claude-opus-5-6"));
        let haiku = works(|model| model.id == "claude-haiku-5-5");
        assert_eq!(haiku.as_deref(), Some("anthropic/claude-haiku-5-5"));
    }
}

//! What to do when a model has no key: where to get one, and which model has one already. The start screen says it
//! before anybody has typed (ui/messages/layout.rs).

use super::config::Registry;
use super::model::{DEFAULT_MODELS, Model, builtins};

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

impl Registry {
    /// What to do about `model`, which has no key. `works`: whether a model has one, in the process that would use it
    pub fn no_key(&self, model: &Model, works: impl Fn(&Model) -> bool) -> NoKey {
        let defaults = || DEFAULT_MODELS.iter().filter_map(|name| self.find(name));
        // With a model that somebody chose, a key for another one would change nothing
        let wanted: Vec<&Model> = match self.is_default(model) {
            true => defaults().collect(),
            false => vec![model],
        };
        let mut found = defaults().chain(&self.models).filter(|model| works(model));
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

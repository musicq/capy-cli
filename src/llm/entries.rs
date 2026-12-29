//! The `[[models]]` entries of the config: each one becomes a model, by itself or `like` another one.

use std::collections::BTreeMap;

use serde::Deserialize;

use super::config::{self, Provider};
use super::model::{self, Api, Model, Price};
use crate::config_file::Mistake;

/// What is wrong with a model, and which of its settings that is
pub(super) struct Wrong {
    setting: &'static str,
    message: String,
}

type Result<T> = std::result::Result<T, Wrong>;

impl Wrong {
    pub(super) fn new(setting: &'static str, message: String) -> Self {
        Self { setting, message }
    }

    /// In entry number `at`, or in the `[providers.NAME]` that it takes the setting from
    fn in_entry(self, at: usize, provider: Option<&str>) -> Mistake {
        let at = at.to_string();
        let shared = ["providers", provider.unwrap_or_default(), self.setting];
        let places: [&[&str]; 3] = [&["models", &at, self.setting], &shared, &["models", &at]];
        Mistake::new(&places, self.message)
    }

    /// In the `[providers.NAME]` of a built-in model
    pub(super) fn in_provider(self, name: &str) -> Mistake {
        Mistake::new(&[&["providers", name, self.setting]], self.message)
    }
}

/// `ensure!` for a model's setting
pub(super) fn check(ok: bool, setting: &'static str, says: impl FnOnce() -> String) -> Result<()> {
    match ok {
        true => Ok(()),
        false => Err(Wrong::new(setting, says())),
    }
}

/// One `[[models]]` entry. Without `like` it defines a complete model and starts fresh, because a different endpoint may
/// reject what capy knows of a built-in one
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Entry {
    /// Select shared settings and supply the first part of the name used by `/model`. `like` can say it too.
    provider: Option<String>,
    /// Keep the service's exact model name, including any slashes it uses for routing.
    id: String,
    /// The model this one takes everything from that the entry doesn't say: `claude-opus-5-6`, or with its provider
    like: Option<String>,
    /// Choose the wire protocol explicitly since a provider name doesn't tell us which API it speaks.
    api: Option<Api>,
    /// Route just this model elsewhere when it needs a different endpoint.
    base_url: Option<String>,
    /// Override the provider's variable for this model. An inline provider key still wins.
    api_key_env: Option<String>,
    /// Cap the reply if the service needs a different limit from the adapter's default.
    max_tokens: Option<u32>,
    /// How many tokens fit, prompt and reply together. Without it capy shows no percentage and doesn't compact by itself.
    context_window: Option<u64>,
    /// Opt into the Messages effort control with this initial level.
    effort: Option<String>,
    /// Require an explicit opt-in before sending images to an unfamiliar model.
    vision: Option<bool>,
    /// Optional list prices in USD per million tokens, for the session cost estimate.
    price: Option<Price>,
}

/// Apply shared settings first so individual entries can override the URL and variable.
pub(super) fn apply_provider(providers: &BTreeMap<String, Provider>, model: &mut Model) {
    if let Some(provider) = providers.get(&model.provider) {
        model.api_key = provider.api_key.clone();
        model.api_key_env = provider.api_key_env.clone();
        if let Some(url) = &provider.base_url {
            model.base_url = url.clone();
        }
    }
}

/// Put the entries' models among the built-in ones. One with the same name takes the other's place, and the last entry
/// of a name counts. An entry may be like one that stands after it
pub(super) fn add(
    models: &mut Vec<Model>,
    entries: Vec<Entry>,
    providers: &BTreeMap<String, Provider>,
) -> std::result::Result<(), Mistake> {
    for (at, entry) in entries.iter().enumerate() {
        let wrong = |wrong: Wrong| wrong.in_entry(at, entry.provider.as_deref());
        entry.check_names().map_err(wrong)?;
    }
    // Where each model comes from: the order in the list, and which of two with one name counts
    let builtins = models.len();
    let mut from: Vec<usize> = (0..builtins).collect();
    let mut open: Vec<(usize, &Entry)> = entries.iter().enumerate().collect();
    while !open.is_empty() {
        // One whose model isn't there yet waits for a later round
        let ready = |entry: &Entry| {
            let like = entry.like.as_deref();
            like.is_none_or(|like| !open.iter().any(|(_, other)| other.is(like, entry)))
        };
        let (now, later): (Vec<_>, Vec<_>) = open.iter().partition(|(_, entry)| ready(entry));
        if now.is_empty() {
            let names: Vec<_> = later.iter().map(|(_, e)| format!("`{}`", e.id)).collect();
            let names = names.join(", ");
            return Err(Mistake::new(
                &[],
                format!("these [[models]] are `like` each other, in a circle: {names}"),
            ));
        }
        let made = now.iter().map(|(at, entry)| {
            let provider = entry.provider.as_deref();
            let made = entry.model(models, providers);
            let mut model = made.map_err(|wrong| wrong.in_entry(*at, provider))?;
            // A setting can come from its provider, also from one that only `like` names
            let checked = config::validate(&mut model);
            checked.map_err(|wrong| wrong.in_entry(*at, Some(&model.provider)))?;
            Ok((builtins + at, model))
        });
        for (order, model) in made.collect::<std::result::Result<Vec<_>, Mistake>>()? {
            let same = |m: &Model| m.provider == model.provider && m.id == model.id;
            match models.iter().position(same) {
                // A later entry was ready earlier
                Some(i) if from[i] > order => {}
                Some(i) => {
                    models[i] = model;
                    // A built-in one's place in the list stays
                    if from[i] >= builtins {
                        from[i] = order;
                    }
                }
                None => {
                    models.push(model);
                    from.push(order);
                }
            }
        }
        open = later;
    }
    let mut sorted: Vec<_> = from.into_iter().zip(std::mem::take(models)).collect();
    sorted.sort_by_key(|(order, _)| *order);
    models.extend(sorted.into_iter().map(|(_, model)| model));
    Ok(())
}

/// The model that `entry` wants to be like
fn find<'a>(models: &'a [Model], like: &str, entry: &Entry) -> Result<&'a Model> {
    let id = &entry.id;
    let provider = entry.provider.as_deref();
    let named: Vec<&Model> = match models.iter().find(|model| model.name() == like) {
        Some(model) => vec![model],
        None => models.iter().filter(|model| model.id == like).collect(),
    };
    let own = |model: &&&Model| provider.is_none_or(|provider| model.provider == provider);
    let mut fitting = named.iter().filter(own);
    let Some(model) = fitting.next() else {
        let message = match named.first() {
            Some(other) => format!(
                "model `{id}` can't be like `{like}`: that is a model of {}, not of {}",
                other.provider,
                provider.unwrap_or_default()
            ),
            None => format!("model `{id}` is like `{like}`, but there is no such model"),
        };
        return Err(Wrong::new("like", message));
    };
    check(fitting.next().is_none(), "like", || {
        format!(
            "model `{id}` is like `{like}`, but more than one provider has that. Write it as provider/id"
        )
    })?;
    check(entry.api.is_none_or(|api| api == model.api), "api", || {
        format!("model `{id}` can't be like `{like}`: they have different `api`s")
    })?;
    Ok(model)
}

impl Entry {
    fn check_names(&self) -> Result<()> {
        let plain =
            |s: &str| !s.is_empty() && !s.contains(|c: char| c.is_whitespace() || c.is_control());
        let invalid = || "invalid model provider or id".into();
        check(plain(&self.id), "id", invalid)?;
        let provider = self.provider.as_deref();
        let provider = provider.is_none_or(|p| plain(p) && !p.contains('/'));
        check(provider, "provider", invalid)?;
        let id = &self.id;
        check(self.like.as_deref().is_none_or(plain), "like", || {
            format!("model `{id}` has an invalid `like`")
        })?;
        let complete = self.like.is_some() || (self.provider.is_some() && self.api.is_some());
        check(complete, "id", || {
            format!("model `{id}` needs `provider` and `api`, or `like`")
        })
    }

    fn model(&self, models: &[Model], providers: &BTreeMap<String, Provider>) -> Result<Model> {
        match &self.like {
            None => self.alone(providers),
            Some(like) => self.like(find(models, like, self)?),
        }
    }

    /// Whether this may be the model `like` that `other` means. One that is like its own name means the built-in model
    /// it replaces
    fn is(&self, like: &str, other: &Entry) -> bool {
        let named = match &self.provider {
            Some(provider) => like == format!("{provider}/{}", self.id),
            None => like
                .strip_suffix(self.id.as_str())
                .is_some_and(|p| p.ends_with('/')),
        };
        let same = self.id == other.id
            && (self.provider == other.provider
                || self.provider.is_none()
                || other.provider.is_none());
        (named || like == self.id) && !same
    }

    /// A model of which capy knows only what the entry says
    fn alone(&self, providers: &BTreeMap<String, Provider>) -> Result<Model> {
        let provider = self.provider.as_deref().unwrap_or_default();
        let api = self.api.unwrap_or(Api::OpenAiCompletions);
        let mut model = Model::new(provider, &self.id, api);
        // Every Claude model has the prompt cache, and without it a thread costs many times as much. Not every service
        // that copies the API takes the field, and one with its own address may be such a service
        model.compat.prompt_caching =
            provider == "anthropic" && api == Api::AnthropicMessages && self.base_url.is_none();
        apply_provider(providers, &mut model);
        self.apply(model)
    }

    /// `other` under this entry's name, with what the entry says about it
    fn like(&self, other: &Model) -> Result<Model> {
        self.apply(Model {
            id: self.id.clone(),
            ..other.clone()
        })
    }

    fn apply(&self, mut model: Model) -> Result<Model> {
        if let Some(level) = &self.effort {
            if model.efforts.is_empty() {
                check(model.api == Api::AnthropicMessages, "effort", || {
                    "omit effort from custom models with api = \"openai\"".into()
                })?;
                model.efforts = model::CLAUDE_EFFORTS;
            }
            model.effort = model.efforts.iter().copied().find(|value| value == level);
            check(model.effort.is_some(), "effort", || {
                format!("expected effort to be one of {}", model.efforts.join(", "))
            })?;
        }
        let window = self.context_window.is_none_or(|window| window >= 1_000);
        check(window, "context_window", || {
            "context_window is in tokens and must be at least 1000".into()
        })?;
        model.max_tokens = self.max_tokens.or(model.max_tokens);
        model.context_window = self.context_window.or(model.context_window);
        model.vision = self.vision.unwrap_or(model.vision);
        if let Some(price) = self.price {
            model.price = Price {
                input: price.input.or(model.price.input),
                output: price.output.or(model.price.output),
                cache_read: price.cache_read.or(model.price.cache_read),
                cache_write: price.cache_write.or(model.price.cache_write),
            };
        }
        if self.api_key_env.is_some() {
            model.api_key_env = self.api_key_env.clone();
        }
        if let Some(url) = &self.base_url {
            model.base_url = url.clone();
        }
        Ok(model)
    }
}

#[cfg(test)]
mod tests {
    use super::super::config::tests::build;
    use super::*;

    fn models(text: &str) -> Vec<Model> {
        build(text).unwrap()
    }

    fn named<'a>(models: &'a [Model], name: &str) -> &'a Model {
        let mut found = models.iter().filter(|model| model.name() == name);
        let model = found.next().unwrap_or_else(|| panic!("no {name}"));
        assert!(found.next().is_none());
        model
    }

    /// The message alone, without its line
    fn error(text: &str) -> String {
        match build(text) {
            Ok(_) => panic!("{text}"),
            Err(problem) => problem.message,
        }
    }

    /// Everything a request depends on
    fn known(model: &Model) -> String {
        format!(
            "{:?}",
            (
                (
                    &model.provider,
                    model.api,
                    &model.base_url,
                    &model.api_key_env
                ),
                (
                    model.max_tokens,
                    model.context_window,
                    model.effort,
                    model.efforts
                ),
                (model.vision, model.price, &model.compat),
            )
        )
    }

    #[test]
    fn a_new_model_is_like_a_known_one() {
        for like in ["claude-opus-5-6", "anthropic/claude-opus-5-6"] {
            let models = models(&format!("[[models]]\nid='claude-opus-5-7'\nlike='{like}'"));
            let new = named(&models, "anthropic/claude-opus-5-7");
            assert_eq!(new.id, "claude-opus-5-7");
            assert_eq!(
                known(new),
                known(named(&models, "anthropic/claude-opus-5-6"))
            );
            assert_eq!(models.last().unwrap().id, new.id);
        }
        let models = models("[[models]]\nid='deepseek-v5'\nlike='deepseek-v4-pro'\neffort='none'");
        let new = named(&models, "deepseek/deepseek-v5");
        assert_eq!((new.effort, new.efforts.len()), (Some("none"), 4));
        assert_eq!(new.compat.reasoning_field, Some("reasoning_content"));
    }

    #[test]
    fn the_documented_entry_loads() {
        let text = include_str!("../../CONFIG.md");
        let start = text.find("[[models]]\nid = \"claude-opus-5-7\"").unwrap();
        let example = text[start..].split("```").next().unwrap();
        assert!(models(example).iter().any(|m| m.id == "claude-opus-5-7"));
    }

    #[test]
    fn what_the_entry_says_wins() {
        let models = models(
            "[providers.anthropic]\napi_key_env='SHARED'\n\
             [[models]]\nprovider='anthropic'\napi='anthropic'\nid='new'\nlike='claude-sonnet-5-6'\n\
             base_url='https://new.example/'\napi_key_env='OWN'\nmax_tokens=1000\ncontext_window=2000\n\
             effort='max'\nvision=false\nprice={ input = 3.0 }",
        );
        let new = named(&models, "anthropic/new");
        assert_eq!(new.base_url, "https://new.example");
        assert_eq!(new.api_key_env.as_deref(), Some("OWN"));
        assert_eq!(
            (new.max_tokens, new.context_window),
            (Some(1000), Some(2000))
        );
        assert_eq!((new.effort, new.vision), (Some("max"), false));
        let sonnet = named(&models, "anthropic/claude-sonnet-5-6");
        assert_eq!(sonnet.api_key_env.as_deref(), Some("SHARED"));
        let price = Price {
            input: Some(3.0),
            ..sonnet.price
        };
        assert_eq!(new.price, price);
        assert!(new.compat.adaptive_thinking && new.compat.prompt_caching);
    }

    #[test]
    fn entries_can_be_like_each_other_in_any_order() {
        let models = models(
            "[[models]]\nid='c'\nlike='b'\nvision=false\n\
             [[models]]\nid='b'\nlike='claude-opus-5-5'\nmax_tokens=5\n\
             [[models]]\nid='claude-opus-5-5'\nlike='claude-opus-5-5'\neffort='low'",
        );
        // The replaced one stays where it was, and the others follow in the file's order
        let ids: Vec<_> = models.iter().map(|model| model.id.as_str()).collect();
        assert_eq!(ids[ids.len() - 2..], ["c", "b"]);
        assert!(ids.iter().position(|id| *id == "claude-opus-5-5").unwrap() < ids.len() - 2);
        let c = named(&models, "anthropic/c");
        assert_eq!(
            (c.effort, c.max_tokens, c.vision),
            (Some("low"), Some(5), false)
        );
        assert_eq!(c.price.input, Some(4.0));
        // The last one of a name counts, though it is made first
        let models = self::models(
            "[[models]]\nid='x'\nlike='y'\n[[models]]\nid='x'\nlike='claude-haiku-5-5'\nmax_tokens=7\n\
             [[models]]\nid='y'\nlike='claude-opus-5-5'",
        );
        assert_eq!(named(&models, "anthropic/x").max_tokens, Some(7));
    }

    #[test]
    fn what_cannot_be_is_said_clearly() {
        for (text, says) in [
            (
                "id='a'\nlike='claude-opus-9'",
                "model `a` is like `claude-opus-9`, but there is no such model",
            ),
            (
                "id='a'\nlike='a'",
                "model `a` is like `a`, but there is no such model",
            ),
            (
                "id='a'\nlike='b'\n[[models]]\nid='b'\nlike='a'",
                "these [[models]] are `like` each other, in a circle: `a`, `b`",
            ),
            (
                "provider='openrouter'\nid='a'\nlike='claude-opus-5-6'",
                "model `a` can't be like `claude-opus-5-6`: that is a model of anthropic, not of openrouter",
            ),
            (
                "api='openai'\nid='a'\nlike='claude-opus-5-6'",
                "model `a` can't be like `claude-opus-5-6`: they have different `api`s",
            ),
            (
                "id='a'\nlike='claude-opus-5-6'\neffort='none'",
                "expected effort to be one of low, medium, high, xhigh, max",
            ),
            ("id='a'", "model `a` needs `provider` and `api`, or `like`"),
            ("id='a'\nlike=''", "model `a` has an invalid `like`"),
        ] {
            assert_eq!(error(&format!("[[models]]\n{text}")), says);
        }
        let two = "[[models]]\nprovider='one'\nid='m'\napi='openai'\nbase_url='http://a'\napi_key_env='K'\n\
                   [[models]]\nprovider='two'\nid='m'\napi='openai'\nbase_url='http://b'\napi_key_env='K'\n";
        let ambiguous = error(&format!("{two}[[models]]\nid='n'\nlike='m'"));
        assert!(ambiguous.contains("more than one provider"), "{ambiguous}");
        let models = models(&format!(
            "{two}[[models]]\nprovider='two'\nid='n'\nlike='m'"
        ));
        assert_eq!(named(&models, "two/n").base_url, "http://b");
    }

    #[test]
    fn a_claude_model_without_like_uses_the_prompt_cache() {
        let caches = |provider: &str, more: &str| {
            let text = format!(
                "[[models]]\nprovider='{provider}'\nid='new'\napi='anthropic'\napi_key_env='K'\n{more}"
            );
            let compat = models(&text).pop().unwrap().compat;
            assert!(!compat.adaptive_thinking && !compat.refusal_fallbacks);
            compat.prompt_caching
        };
        assert!(caches("anthropic", ""));
        assert!(!caches("anthropic", "base_url='https://proxy.example'"));
        assert!(!caches("other", "base_url='https://other.example'"));
    }
}

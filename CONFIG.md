# Models and credentials

Capy reads `~/.capy/config.toml` once at startup. The file is optional.
Without it, Capy starts with `deepseek/deepseek-flash`. Use `/model` to pick
a model, or `/model anthropic/claude-opus-5-5` to switch by name.
`/config` shows the file status, startup model, endpoints and credential
sources. Neither command runs `ant`.

When you switch model or effort, Capy saves the choice for the next start by
setting the top-level `model` and `effort` lines in this file. It creates the
file if needed and leaves everything else as it is, comments included. It
only writes `effort` when it differs from the model's default. If the file
isn't valid TOML, Capy leaves it alone and shows an error instead.

```toml
model = "anthropic/claude-opus-5-5"
# effort = "xhigh"  # optional; must be a level the startup model offers

[providers.anthropic]
api_key_env = "CLAUDE_API_KEY"
# api_key = "replace-with-your-key"
# base_url = "https://api.anthropic.com"

[providers.deepseek]
api_key_env = "DEEPSEEK_API_KEY"

[[models]]
provider = "openrouter"
id = "some/model"
api = "openai"
base_url = "https://openrouter.ai/api/v1"
api_key_env = "OPENROUTER_API_KEY"
max_tokens = 32000
vision = false
price = { input = 1.0, output = 5.0, cache_read = 0.1, cache_write = 1.25 }
```

Replace `some/model` with the endpoint's model ID. Capy splits names at
the first slash, so the example is selected with `/model openrouter/some/model`.

## Key lookup

1. The provider's inline `api_key` takes priority.
2. Capy checks the variable named by `api_key_env`.
3. DeepSeek checks `DEEPSEEK_API_KEY`. Anthropic checks `ANTHROPIC_API_KEY`
   and then `CLAUDE_API_KEY`. Either works without a config file.
4. For the Anthropic provider using the Messages API, Capy then tries the
   account signed in with `ant auth login` when sending a request.

Use only trusted endpoints. Overriding a built-in provider's `base_url`
directs its credentials and conversation to that URL. To use independent
credentials for a compatible service, give it a separate provider name.

## Web search

Capy offers `web_search` and `web_fetch` to every chat model, including Claude
and custom models, when it finds a DeepSeek key at startup. Set
`DEEPSEEK_API_KEY` or configure `api_key_env` or `api_key` under
`[providers.deepseek]`. Check `/config` for the status and key source.
Without a key, both tools are omitted.

These tools run without an approval prompt. **Queries and URLs go to DeepSeek
even when chatting with Claude.** Results go back to the active chat model.
Keep secrets out of queries and URLs. A provider-level `base_url` routes both
tools and the key through that endpoint instead of `https://api.deepseek.com`.
Capy keeps proxy path prefixes and appends `/v1/tools/search` or
`/v1/tools/fetch`, using a trailing `/v1` only once. Individual `[[models]]`
overrides apply only to chat.

[DeepSeek Search and Fetch](https://api-docs.deepseek.com/guides/search/)
each cost $0.75 per 1,000 successful requests with results. Empty searches
and errors are free. Search returns 8 results by default (1–20). Fetch
returns up to 48,000 characters of Markdown per call. Continuing with
`offset` skips that many characters from the start of the page and makes
another request. The session cost estimate includes these charges.

## Custom models

Each `[[models]]` entry requires `provider`, `id` and `api`. Set `api` to
`"openai"` for Chat Completions (Capy appends `/chat/completions`) or
`"anthropic"` for Messages (Capy appends `/v1/messages`). A new provider
needs a `base_url` and a key source. You can share settings under
`[providers.NAME]`. An entry's `base_url` and `api_key_env` override the
corresponding provider settings.

A matching provider and ID replaces the entire model definition. Custom
entries default to text only, with no reasoning extensions or server-side
fallbacks. If `max_tokens` is omitted, Capy uses the Chat Completions
server default or sends 16,000 for Messages, which requires a limit.

Optional `price` sets list prices in USD per million tokens for the session
cost estimate (`input`, `output`, `cache_read`, `cache_write`, all optional
and non-negative). Models without prices show `—` for their cost.

Invalid configuration triggers a startup warning and restores the built-ins.
An unknown startup model falls back to `deepseek/deepseek-flash` while
keeping valid provider settings and model definitions.

## Thinking effort

In `/model`, use ← or → on a model's row to change its effort, then press
Enter to switch to that model at that level. For the current model, use
`/effort` to choose a level or set it directly with `/effort xhigh`. During
a session Capy remembers each model's level; the model you end on and its
level are saved for the next start. Changing effort mid-conversation
restarts the Anthropic prompt cache once.

Both built-in DeepSeek models offer [`none`, `low`, `high` and `max`](https://api-docs.deepseek.com/api/create-chat-completion/).
They start at `high`. Use `/effort none` to turn thinking off. Custom
`[[models]]` entries with `api = "openai"` must omit `effort`.

The built-in Claude models support `low`, `medium`, `high`, `xhigh` and `max`.
Custom `[[models]]` entries with `api = "anthropic"` can opt into these five
levels by setting a default, for example `effort = "medium"`. Omit it for
endpoints that do not support effort.

## Built-in Claude models

All four support [vision and 128,000 output tokens](https://platform.claude.com/docs/en/models/overview).
Capy uses [adaptive thinking](https://platform.claude.com/docs/en/build-with-claude/thinking/adaptive)
without a [fixed thinking budget](https://platform.claude.com/docs/en/build-with-claude/extended-thinking).
All four accept [effort](https://platform.claude.com/docs/en/build-with-claude/effort).
Capy retains high effort for Opus coding tasks and follows the documented
defaults for the others.

| Anthropic model ID | Capy effort | [Server-side refusal fallback](https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback/server-side-fallback) |
| --- | --- | --- |
| `claude-fable-5-2` | high | default |
| `claude-opus-5-5` | high | default |
| `claude-sonnet-5-5` | high | default |
| `claude-haiku-5-5` | medium | unsupported |

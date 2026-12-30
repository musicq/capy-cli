# Models and credentials

Capy keeps its files in `~/.capy`: this config file, input history, user
skills, threads and installed versions. Set `CAPY_HOME` to use another
directory instead (empty counts as unset); wherever this page says `~/.capy`,
read that directory.

Capy reads `~/.capy/config.toml` once at startup. The file is optional.
Without a `model` in it, Capy starts with the first of these that has a
[key](#key-lookup): `deepseek/deepseek-flash`, `anthropic/claude-opus-5-6`. With
no key it is DeepSeek. Use `/model` to pick a model, or `/model anthropic/claude-opus-5-5` to switch by name.
`/config` shows the file status, startup model, endpoints and credential
sources. Neither command runs `ant`.

For one-off runs, `capy -p` takes `-m provider/id` and `--effort level`.
They are not saved. See [HEADLESS.md](HEADLESS.md).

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
context_window = 200000
vision = false
price = { input = 1.0, output = 5.0, cache_read = 0.1, cache_write = 1.25 }
```

Replace `some/model` with the endpoint's model ID. Capy splits names at
the first slash, so the example is selected with `/model openrouter/some/model`.
A model with `vision = false` gets no pictures: Capy refuses a message with one, and
`read_file` says that the model can't see them.

### Mistakes in this file

A setting that Capy doesn't know, mistyped or from another version, is left out
and named in a warning. Everything else in the file counts:

```
⚠ ~/.capy/config.toml: unknown setting compaction.att (line 3), did you mean at?
```

The warning is in the message area, on stderr for `capy -p`, and in `/config`.

Capy doesn't start with a file that can't be read, that isn't TOML, or that has a
value of the wrong type or one that isn't allowed. It says where, and exits with 2:

```
capy: ~/.capy/config.toml, line 12: [compaction] at is a percentage from 10 to 95
```

It could go on with its defaults, but those are another provider, another key and
saved threads. What doesn't talk to a model works with any file: `capy threads`,
`capy update`, `capy --help`. A TUI that restarts after an update, and a thread's
background process, go on with the defaults and a warning, because stopping would
lose work. Until the file is repaired they save no new threads and delete no old
ones: the file may be what forbids it. Threads that are already saved go on being
saved.

An [MCP server](#mcp-servers) with a mistake is only skipped, with a warning.

None of these messages shows a value, because that can be a key.

## Key lookup

1. The provider's inline `api_key` takes priority.
2. Capy checks the variable named by `api_key_env`.
3. DeepSeek checks `DEEPSEEK_API_KEY`. Anthropic checks `ANTHROPIC_API_KEY`
   and then `CLAUDE_API_KEY`. Either works without a config file.
4. For the Anthropic provider using the Messages API, Capy then tries the
   account signed in with `ant auth login` when sending a request, if there is
   an `ant` in your `PATH`. It isn't asked before, because that takes a while.
   Apache's build tool is called `ant` too, and doesn't count.

When the model you start with has no key, the start screen says how to get one,
and which other model has one.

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

A `[[models]]` entry adds a model, or replaces the one with the same provider
and ID.

### A new model of a provider Capy knows

When a new model comes out, say which one it is like. It works at once, without
a new version of Capy:

```toml
[[models]]
id = "claude-opus-5-7"
like = "claude-opus-5-6"
```

It takes everything Capy knows about the other model: provider, protocol,
endpoint and key, prompt cache, thinking, effort levels, server-side refusal
fallback, images, limits, context window and prices. Every field the entry has
wins over that; of `price`, each of the four numbers does. So check the new
model's prices and limits, and add what differs.

`like` is the ID of a built-in model or of another entry, wherever that stands,
or `provider/id` if two providers have the ID. `provider` and `api` can be left
out. An entry that is like its own ID changes a built-in model: `id` and `like`
are the same, and the other fields say what is different.

The other model must be of the same provider. For another service that offers
the same models, change `base_url` under `[providers.NAME]`, or describe the
model in full, as below. A `like` that names no model, one of another provider,
or models that are like each other in a circle are errors.

### Any other model

Without `like` an entry requires `provider`, `id` and `api`. Set `api` to
`"openai"` for Chat Completions (Capy appends `/chat/completions`) or
`"anthropic"` for Messages (Capy appends `/v1/messages`). A new provider
needs a `base_url` and a key source. You can share settings under
`[providers.NAME]`. An entry's `base_url` and `api_key_env` override the
corresponding provider settings.

Capy then knows only what the entry says: text only, no thinking, no effort
levels, no server-side fallbacks, no prices. There is one exception. With
`provider = "anthropic"`, `api = "anthropic"` and no `base_url` in the entry,
Capy asks for the prompt cache, because every Claude model has it and a thread
costs several times as much without it. For thinking and the rest, use `like`.

If `max_tokens` is omitted, Capy uses the Chat Completions
server default or sends 16,000 for Messages, which requires a limit.
`context_window` is how many tokens fit into the model's context, prompt and
reply together. The built-in models have theirs.

Optional `price` sets list prices in USD per million tokens for the session
cost estimate (`input`, `output`, `cache_read`, `cache_write`, all optional
and non-negative). Models without prices show `—` for their cost.

With an unknown startup model Capy starts as without one, and with a
warning, while keeping provider settings and model definitions. An `effort` that
the model doesn't have falls back to the model's default. Nobody would read the
warning of a `capy -p`: that names the ones there are and exits with 2, unless
`-m` or `--effort` says something else or a continued thread has its own.

## Thinking effort

In `/model`, use ← or → on a model's row to change its effort, then press
Enter to switch to that model at that level. For the current model, use
`/effort` to choose a level or set it directly with `/effort xhigh`. During
a session Capy remembers each model's level; the model you end on and its
level are saved for the next start. Changing effort mid-conversation
restarts the Anthropic prompt cache once.

Both built-in DeepSeek models offer [`none`, `low`, `high` and `max`](https://api-docs.deepseek.com/api/create-chat-completion/).
They start at `high`. Use `/effort none` to turn thinking off. Custom
`[[models]]` entries with `api = "openai"` and without `like` must omit `effort`.

The built-in Claude models support `low`, `medium`, `high`, `xhigh` and `max`.
Entries with `like` have the other model's levels, and `effort` sets where they
start. Other `[[models]]` entries with `api = "anthropic"` can opt into these five
levels by setting a default, for example `effort = "medium"`. Omit it for
endpoints that do not support effort.

## Built-in Claude models

All six support [vision and 128,000 output tokens](https://platform.claude.com/docs/en/models/overview).
Capy uses [adaptive thinking](https://platform.claude.com/docs/en/build-with-claude/thinking/adaptive)
without a [fixed thinking budget](https://platform.claude.com/docs/en/build-with-claude/extended-thinking).
All six accept [effort](https://platform.claude.com/docs/en/build-with-claude/effort).
Capy retains high effort for coding with Opus 5.5 and follows the documented
defaults for the others. The 5.6 models start at medium, as Anthropic
recommends. [Opus 5.6](https://platform.claude.com/docs/en/models/opus-5-6/overview)
needs an Anthropic organization with 30 days of data retention.

The 5.6 models check that nothing before a thinking block has changed. Capy only
ever adds to a conversation, but the system prompt names the model, so the first
request after a switch can be refused; Capy then sends it again without the
earlier thinking, and you notice nothing.

| Anthropic model ID | Capy effort | [Server-side refusal fallback](https://platform.claude.com/docs/en/build-with-claude/refusals-and-fallback/server-side-fallback) |
| --- | --- | --- |
| `claude-fable-5-2` | high | default |
| `claude-opus-5-6` | medium | default |
| `claude-opus-5-5` | high | default |
| `claude-sonnet-5-6` | medium | default |
| `claude-sonnet-5-5` | high | default |
| `claude-haiku-5-5` | medium | unsupported |

## Your own instructions

What you want from Capy in every project goes into `~/.capy/AGENTS.md`:

```markdown
- Answer briefly.
- Never add a dependency without asking.
```

Capy reads it when a thread starts, together with the project's instructions: the
`AGENTS.md` (or `CLAUDE.md`) in each folder from the Git root down to the one you
start in. The project's come later and win where they say something else. All of
them together may have 32 KiB; when they have more, yours is cut off first, then
the outermost ones. A change counts for new threads: an open one keeps what it
started with, so that the prompt cache holds.

`/config` shows which files a thread has. Sub-agents get neither yours nor the
project's: whoever writes their task has read them. No instructions can approve
anything, and commands and file tools can't open the file: `~/.capy` is closed for
them.

## Skills

Capy supports [Agent Skills](https://agentskills.io): folders containing a
`SKILL.md` file (with optional sibling resources such as `scripts/`,
`references/`, or `assets/`). Skills are discovered once at session start and
stay frozen for the session so the prompt cache holds.

### Where to put skills

Capy scans `*/SKILL.md` in project directories first, then user directories:

1. **Project** (for each directory from the workspace root up to the Git root,
   inclusive, nearest first; outside a Git repository, only the workspace root):
   - `<dir>/.capy/skills/`
   - `<dir>/.agents/skills/`
   - `<dir>/.claude/skills/`
2. **User**:
   - `~/.capy/skills/`
   - `~/.agents/skills/`
   - `~/.claude/skills/`

This matches the directory conventions used by Codex (`.agents/skills` up to
the repo root and `~/.agents/skills`), opencode (`.claude/skills` and
`.agents/skills` up to the Git worktree root plus global folders), and Claude
Code (`.claude/skills` and `~/.claude/skills`), so existing project and
personal skills work without copying.

#### Precedence and duplicates

Nearer project directories beat farther project directories, and project skills
beat user skills. Within one directory level, `.capy` beats `.agents`, which
beats `.claude`. The first skill found for a given name wins.

The same folder reached more than once (for example via symlinks, when the
workspace is the repo root, or when the workspace is `$HOME`) is deduplicated
by canonical path and loaded once. Distinct lower-precedence copies with the
same name are shadowed silently at startup and shown under that skill in
`/skills` (`also in ..., shadowed`). Invalid skills and cap overflow still
produce one startup warning. Capy loads up to 100 skills per session and skips
`SKILL.md` files larger than 128 KiB.

#### Disabling external skill folders

To skip the borrowed `.agents/skills` and `.claude/skills` folders (both
project and user) and load only `.capy/skills` and `~/.capy/skills`, set
`CAPY_DISABLE_EXTERNAL_SKILLS=1` in the environment or disable them in
`~/.capy/config.toml`:

```toml
[skills]
external = false
```

`external` defaults to `true`. `.capy/skills` folders are always read.

### `SKILL.md` format

Each skill lives in its own folder `<name>/SKILL.md` and starts with YAML
frontmatter followed by Markdown instructions:

```markdown
---
name: pdf-processing
description: Extract text, fill forms, and merge PDF documents. Use when working with PDF files.
---

# PDF Processing
Follow these steps using `scripts/extract.py`...
```

Frontmatter rules (per the Agent Skills specification):

- `name` (required): 1–64 characters, lowercase alphanumeric characters and
  hyphens (`-`) only, no leading/trailing `-`, no consecutive `--`, and must
  match the parent folder name.
- `description` (required): non-empty, up to 1,024 characters. Describe both
  what the skill does and when to use it.
- Optional fields (such as `license`, `compatibility`, `metadata`, or
  `allowed-tools`) are accepted.

### How to invoke

- **Automatic (progressive disclosure)**: Capy includes only each skill's
  `name`, `description`, and absolute `SKILL.md` path in the system prompt—never
  the bodies. When a task matches a skill, the model reads its `SKILL.md` with
  `read_file` and resolves relative paths from that skill's folder.
- **Explicit slash command**: Type `/<skill-name> [args]` (or pick a skill from
  the command palette that `/` opens, where skills appear after built-in
  commands). Capy sends the
  skill's `SKILL.md` body, its folder path, and your arguments to the model
  while keeping the short `/<skill-name> [args]` line on screen. A skill picked
  from the palette is sent without arguments, and text on the lines below the
  command stays in the input box. Built-in
  command names (`/model`, `/effort`, `/compact`, `/config`, `/skills`, `/md`) always win
  over skills with the same name.
- **Inspect loaded skills**: Run `/skills` to list every loaded skill with its
  source label, path, and any shadowed lower-precedence copies. Like `/config`
  and `/mcp`, it opens in the command palette and adds nothing to the
  conversation: ↑↓ and PageUp/PageDown scroll, dragging copies, Esc leaves.

## MCP servers

Capy can use the tools of [Model Context Protocol](https://modelcontextprotocol.io)
servers with every model. Add one `[mcp_servers.NAME]` table per server:

```toml
[mcp_servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "replace-with-your-token" }
# env_vars = ["HTTPS_PROXY"]   # copied from capy's environment when set
# cwd = "~/src"
# approval = "allow"           # default "ask"
# enabled = false

[mcp_servers.docs]
url = "https://example.com/mcp"
bearer_token_env = "DOCS_TOKEN"
# headers = { "X-Api-Key" = "replace-with-your-key" }
# startup_timeout_sec = 30
# tool_timeout_sec = 120
```

Each server needs exactly one of `command` (a local program speaking stdio)
or `url` (streamable HTTP). Names may use letters, digits, `_` and `-`.

| Field | Applies to | Meaning |
| --- | --- | --- |
| `command`, `args` | stdio | The program to start and its arguments |
| `env` | stdio | Variables to set for the server |
| `env_vars` | stdio | Variables to copy from capy's environment |
| `cwd` | stdio | Working directory (`~/` is expanded); default capy's |
| `url` | HTTP | The server's endpoint |
| `headers` | HTTP | Extra request headers |
| `bearer_token_env` | HTTP | Send `Authorization: Bearer` with this variable's value |
| `approval` | both | `"ask"` (default) or `"allow"` |
| `enabled` | both | `false` keeps the entry but doesn't start it |
| `startup_timeout_sec` | both | Time to start, handshake and list tools (default 30) |
| `tool_timeout_sec` | both | Time for one tool call (default 120) |

A stdio server doesn't inherit capy's whole environment, so your model API
keys stay with capy. It gets `HOME`, `PATH`, `USER`, `LOGNAME`, `SHELL`,
`LANG`, `LC_ALL`, `TERM`, `TMPDIR` and `TZ` (and their Windows
counterparts), then the variables named in `env_vars`, then `env`. Its
stderr is captured and never drawn over the screen; the last line appears
in the failure reason if the server doesn't start.

Servers start in the background when capy starts, so a slow or broken
server doesn't hold anything up. A toast reports each one as it connects or
fails, and `/mcp` lists every server with its transport, state, tools and
approval mode. It never shows `env` values, headers or URL paths.

Tools appear to the model as `mcp__<server>__<tool>`, with characters other
than letters, digits, `_` and `-` replaced by `_` and long names cut to 64
characters. The tool list is fixed when a message is sent: a server that is
still connecting adds its tools from the next message on. After that the
list only grows. A server that stops keeps its tools listed and its calls
fail, and servers' tool-list change notifications are ignored, so the
prompt cache keeps working.

MCP tools can do anything their server can, so with `approval = "ask"` every
call stops in the approval panel showing the tool and its arguments. Set
`approval = "allow"` only for servers you trust. Their output is passed to
the model as untrusted data. Text is passed on as is (up to 30,000
characters); images go to models with vision and become a note for the
others; audio, binary resources and other content are summarized in a line.
Cancelling a turn (Esc) cancels a running call. Capy stops stdio servers
when it exits.

A bad entry is skipped with a startup warning that names the server and
the problem without quoting values. Other servers and the model settings
in the file still apply. A setting that Capy doesn't know is left out, and its
server starts.

## Threads

Every conversation is a thread, saved under `~/.capy/threads/<id>/` from its
first message on. Quitting leaves it there; starting capy and quitting without
typing saves nothing.

```toml
[threads]
keep_days = 90    # remove threads with no activity for this many days; 0 keeps every thread
persist = true    # false: new threads are not written to disk and can't be resumed
```

- What `/undo` needs to bring files back is in the thread's folder too. It can
  be large, so capy removes it 7 days after the thread was last used, whatever
  `keep_days` says. In a thread that isn't saved, `/undo` only takes back
  messages.
- `capy -c` (`--continue`) reopens the newest thread of the project (the git
  root, else the working directory). `capy -r ID` (`--resume`) opens one by
  id or a unique prefix of it; `capy -r` alone opens a list to choose from.
- In the TUI, `/resume` lists this project's threads (type to filter, Enter
  opens, Esc leaves) and `/resume ID` opens one directly. `/new` starts a
  fresh thread. Neither works while a reply is running. The header shows the
  current thread's short id.
- `capy threads` lists this project's threads, newest first; `--all` lists
  every project's, `--json` prints them as JSON. `capy threads rm ID`
  removes one, `capy threads prune` removes the old ones now.
- `capy threads` and `/resume` show what a live thread is doing: `running`,
  `waiting for approval` or `idle`. Live threads are never pruned or removed.
- Capy prunes old threads when the TUI starts. A failure there is a warning
  in the message area, never a startup error.
- A resumed thread keeps the system prompt, skills, model and effort it was
  started with. If its model is no longer configured, capy says so and uses
  the startup model.
- With `persist = false`, threads already on disk can still be resumed. A thread
  that isn't saved ends when you quit, also in the middle of a reply.

### Long threads

The border of the input box shows how full the model's context window is, in
front of what the thread has used in total: `41% · 1.2M tokens`. `~` marks an
estimate, for example after `/model`, until the next reply. Point at it for the
numbers. For custom models it needs `context_window`.

`/compact` replaces the conversation so far with a summary that the thread's
model writes, together with your own messages and an excerpt of the last steps.
Nothing is deleted: the messages stay on screen and on disk, and a click on the
line `▸ Compacted · 680k → ~38k tokens` shows the summary. Text after the
command says what to take special care of: `/compact keep the API decisions`.
Esc cancels it, and the thread is as before. Messages you send meanwhile wait
until it is done.

Capy also does it by itself when the conversation gets long, before the next
request, also in the middle of a long task. The work then goes on. That is at
400,000 tokens, or at 80% of the model's context window when that is less: a
longer thread costs more with every request, and the answers don't get better.

```toml
[compaction]
auto = true    # false: only /compact
at = 80        # how full the window may get, in percent (10 to 95).
               # With this line it is exactly that, also above 400,000 tokens
```

The card over the token count says how full the window is, and at how many
percent of it capy compacts. For a custom model without `context_window`, capy
compacts when the service says that the conversation is too long. If the
summary fails, capy says so, goes on without it, and tries again a little
later. When compacting doesn't free enough any more, it stops doing it by
itself and says that too.

Leave `[compaction]` and `context_window` out of the file if you also use a capy
from before this: it doesn't know them and ignores the whole file then.
Such a capy also sends the whole conversation of a compacted thread again.

## Title and notifications

While Capy runs, the title of the window or tab says what the thread does:
`capy · api-server` when nothing runs, `working · api-server` during a reply, and
`needs you · api-server` when Capy asks something. The name is that of the
project's folder. Your old title comes back when Capy ends; a terminal that can't
bring it back shows the folder's name until your shell sets another one.

While you are in another window or tab, Capy calls you when it asks something, and
when a reply is over that took 10 seconds or more: `api-server needs you: git push
origin main`, `api-server: done`, `api-server: failed`. It doesn't for a reply that
you cancelled, nor between replies that follow each other.

iTerm2, Ghostty, WezTerm and kitty show this as a notification of the system, if
you allow it there. Every other terminal gets the bell, which most of them turn
into a mark on the tab.

```toml
[tui]
notify = "unfocused"   # "always": also while the window is in front; "off": never
title = true           # false: capy leaves the title alone
```

Your terminal has to say whether its window is in front. One that doesn't counts as
in front, so there is nothing until you set `"always"`. tmux says it only with
`set -g focus-events on` in `~/.tmux.conf`; in tmux it is always the bell.

## Background processes

Each open thread runs in a background process of its own. The TUI only shows
it, so quitting or closing the terminal during a reply leaves the thread
running:

```
This thread is still running in the background.
To go back to it:  capy -r 0193a5b2c4d1
```

- `capy attach ID` opens a thread from any directory. `capy -c` and `capy -r`
  attach too. Several windows can show the same thread.
- `capy threads stop ID` ends a thread's process and cancels a running reply. The
  thread stays on disk. If the process doesn't answer, add `--force`.
- An approval waits until you are back, up to 24 hours. Then it is denied.
- An idle process without a window ends after 10 minutes. Until then it keeps
  the config, environment and MCP servers it was started with. To apply a change
  to this file to a thread, stop the thread's process and open it again. One
  whose model has no key ends at once, so a key that you set counts when you
  open the thread again.
- If the process dies, capy starts another one and shows the thread again. A
  reply that was being written is lost; send a message to pick it up.
- The log is `~/.capy/logs/daemon.log`. It never holds messages, tool output or
  keys.
- If the TUI itself crashes, it says so and names a report,
  `~/.capy/logs/crash-….txt`. The newest ten are kept. Read one before you send
  it to anybody: its message can quote a piece of text.

```toml
[daemon]
enabled = true          # false: threads run in the TUI itself
follow_updates = true   # false: a background process keeps its version until it ends
```

With `enabled = false`, or `CAPY_NO_DAEMON=1` in the environment, there are no
background processes: quitting cancels a running reply, closing the window or
`kill` interrupts it, and a thread can be open in one window only. Capy does the
same, and says so, when it can't start a background process.

## Updates

Capy installed with `install.sh` lives in `~/.capy/versions/<version>/capy`;
`~/.capy/current` points at the version new processes start, and
`~/.local/bin/capy` links to it. `capy update` installs the newest release
next to the running one and moves `current`. Open capy windows keep their
version until they restart. A thread's background process switches to the
version of its window by itself, once no reply is running.

```toml
[update]
mode = "auto"              # "auto": download and install in the background; "notify": only say so; "off"
check_interval_hours = 6   # background checks, at most this often per machine
# pin = "0.3.2"            # stay on (or go to) exactly this version
```

- `capy update`: check now and install if there is a newer version.
- `capy update --check`: only check.
- `capy update --rollback`: go back to the version installed before. The one
  you left is skipped until a newer release comes out. Background processes
  that run it switch back too, each when its thread is idle.
- `capy update --status`: installed versions, the last check and its error.

The TUI checks in the background when it starts and whenever a check is due
while it is open. When a new version is installed and ready, a toast says so
and a label like `↑ 0.4.0` appears next to the model name under the input box.
It also appears, within a minute, when another capy or `capy update` installed
the version.

Click the label or type `/update` to restart into the new version in the same
terminal. The thread opens again with your draft, attached images, scroll
position, open tool rows, input box height and usage display. The output of
local commands such as `/model NAME` is not restored.

- To keep a draft, click the label, or type `/update` on a line of its own
  above the draft.
- A running reply goes on in the background process and is there again after the
  restart. Without a background process `/update` is refused until the reply is
  finished.
- With `[threads] persist = false`, `/update` starts a new thread: the
  conversation is not on disk, so it is lost. The draft is kept.
- `/update` never downloads anything. If no update is ready, it says so.

In `notify` mode, or if the background install failed, there is no label; a
line in the message area says to run `capy update`. `capy -p` never checks.

Every release manifest is signed with capy's release key and checked
before anything is downloaded; the archive must match the signed size and
SHA-256, and the new binary must report the expected version before
`current` moves. Capy never installs an older version than the one running,
except with `pin` or `--rollback`.

Installs capy doesn't manage (Homebrew, `cargo install`, npm, a copy
elsewhere) are never replaced: capy only tells you how to update them, and
`/update` does the same.
Development builds (`cargo build`, `cargo run`) don't check on their own.

| Variable | Effect |
| --- | --- |
| `CAPY_NO_UPDATE=1` | No check and no download, not even `capy update`. |
| `CI` | No background check (an explicit `capy update` still runs). |
| `CAPY_UPDATE_URL` | Release base URL instead of `https://github.com/musicq/capy-cli/releases` (mirrors, tests). The signature is still required. |

With a mistake in `[update]`, `capy update` still works and says what is wrong.
Nothing is updated in the background then.

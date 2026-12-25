# capy

A coding agent in your terminal. You describe a task; capy reads and edits
files, runs commands and reports back.

- **Models:** Anthropic (Claude) and DeepSeek are built in. Other services
  with an OpenAI- or Anthropic-compatible API can be added in the config.
- **Tools:** reading, writing and editing files, `ls`, `glob`, `grep` and
  `bash`. Risky commands and edits outside the project ask first.
- **Web search and fetch** through DeepSeek, for every model, when a DeepSeek
  key is set.
- **MCP servers** and [Agent Skills](https://agentskills.io), including the
  skills you already have in `.claude/skills` and `.agents/skills`.
- **Threads:** conversations are saved on disk and run in the background, so you
  can quit, even in the middle of a reply, and pick them up later.
- **Sub-agents:** for a broad question capy can start up to four helpers that
  look things up in parallel and report back. They only read.
- **Headless mode:** `capy -p` runs one task for scripts and other agents.

## Install

macOS and Linux, arm64 and x86_64:

```sh
curl -fsSL https://github.com/musicq/capy-cli/releases/latest/download/install.sh | sh
```

This puts capy in `~/.capy` and links it as `~/.local/bin/capy`, which must be
on your `PATH`. Installed this way, capy keeps itself up to date.

Use the script rather than downloading an archive in a browser: macOS marks
browser downloads as quarantined and blocks capy, which is not notarized.
Files fetched by the script are not marked.

> No release has been published yet. Until the first one, build from source.

From source, with a recent stable Rust toolchain:

```sh
cargo install --locked --git https://github.com/musicq/capy-cli
```

Capy doesn't update a build installed with cargo. Run the command again to get
a newer one.

## First run

Set an API key and start capy in your project:

```sh
export DEEPSEEK_API_KEY=...    # the default model, and web search
export ANTHROPIC_API_KEY=...   # Claude models
cd ~/code/app
capy
```

One key is enough. Capy starts with `deepseek/deepseek-flash`; type `/model` to
switch, and capy remembers your choice. `/config` shows which keys it found.
[CONFIG.md](CONFIG.md) covers other key sources, custom models, MCP servers
and skills.

Capy keeps its files in `~/.capy`. Set `CAPY_HOME` to use another directory.

## Usage

```sh
capy                 # start a new thread in this directory
capy -c              # continue this project's most recent thread
capy -r              # choose a thread to resume; `capy -r ID` opens one directly
capy attach ID       # open a thread from any directory, also while it is running
capy threads         # list this project's threads; also `threads rm ID` and `threads prune`
capy threads stop ID # end a running thread's background process
capy -p "explain the failing test"        # run one task, print the answer and exit
cat build.log | capy -p "why did this fail?"
capy -p --detach "fix the failing test"   # the same in the background; prints the thread's id
capy update          # install the newest release; also --check, --status and --rollback
```

When you quit, capy prints the command that opens the thread again. Quitting
during a reply leaves the thread running, and the same command goes back to it.
In the TUI, type `/` to see the commands and your skills.

You can go on typing while capy works: Enter sends the message into the running
reply (a command that is running moves to the background), Tab keeps it for
afterwards, and Esc stops the reply. `/tasks` lists the commands and sub-agents
that run in the background, with their output.

A sub-agent is a row in the conversation; click it, or choose it in `/tasks`, to
see what it does, and press S there to stop it. Esc stops only the reply. It
searches and reads files and the web, and can't change files or run commands. It
uses the thread's model unless you ask for another one, in the chat or in
`AGENTS.md` ("use Haiku for searches"); only models you have a key for can be
chosen. Its tokens and cost count towards the thread's; point at the cost to see
its share. `capy -p` doesn't use sub-agents yet.

When the provider is overloaded, limits the rate or can't be reached, capy waits
and tries again by itself, for about 13 minutes. A line above the input box
counts down; Esc stops it. After that your message is still in the thread, and
"continue" picks it up.

Commands and file tools stay inside your project: the rest of your home folder,
your keys and other projects are closed until you open them, when capy asks or
with `/allow`. `/sandbox` shows what is open. The network isn't closed, so this
doesn't stop a command from sending your project away; [SANDBOX.md](SANDBOX.md)
says what else it doesn't protect from. On Linux before 7.1 it is only complete
with bubblewrap installed.

When a thread gets long, capy replaces what the model has of it with a summary,
by itself when the model's context window is nearly full or on `/compact`.
Everything stays on screen.

`capy -p` denies
anything that would ask for approval unless you pass `--allow-risky`.
`capy --help` lists every flag.

## Documentation

- [CONFIG.md](CONFIG.md): models, keys, skills, MCP servers, threads, updates
- [SANDBOX.md](SANDBOX.md): what commands can reach, opening more, and the limits
- [HEADLESS.md](HEADLESS.md): `capy -p`, output formats and exit codes
- [docs/testing.md](docs/testing.md): running and writing tests
- [docs/release.md](docs/release.md): making a release
- [docs/design/daemon.md](docs/design/daemon.md): design of threads, background processes and updates
- [docs/design/compaction.md](docs/design/compaction.md): design of compaction
- [docs/design/sandbox.md](docs/design/sandbox.md): design of the sandbox

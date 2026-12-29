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
- **Undo:** `/undo` takes back your last message and what capy did to the files,
  and leaves alone what you changed yourself.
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
export DEEPSEEK_API_KEY=...    # DeepSeek models, and web search
export ANTHROPIC_API_KEY=...   # Claude models
cd ~/code/app
capy
```

Or give it the first message right away: `capy "fix the failing test"`.

One key is enough. Capy starts with `deepseek/deepseek-flash` if it has a key for
it, otherwise with `anthropic/claude-opus-5-6`. Type `/model` to switch, and capy
remembers your choice. `/config` shows which keys it found.
[CONFIG.md](CONFIG.md) covers other key sources, custom models, MCP servers
and skills.

Capy follows the `AGENTS.md` (or `CLAUDE.md`) of your project. What you want in
every project goes into `~/.capy/AGENTS.md`.

Capy keeps its files in `~/.capy`. Set `CAPY_HOME` to use another directory.

## Usage

```sh
capy                 # start a new thread in this directory
capy "fix the test"  # the same, and send this message; also with -c and -r. One word: capy -- word, or capy -c word
capy -m anthropic/claude-opus-5-6         # with this model, just for this thread; also --effort LEVEL
capy -c              # continue this project's most recent thread
capy -r              # choose a thread to resume; `capy -r ID` opens one directly
capy attach ID       # open a thread from any directory, also while it is running
capy threads         # list this project's threads; also `threads rm ID` and `threads prune`
capy threads stop ID # end a running thread's background process
capy -p "explain the failing test"        # run one task, print the answer and exit
cat build.log | capy -p "why did this fail?"
capy -p --detach "fix the failing test"   # the same in the background; prints the thread's id
capy update          # install the newest release; also --check, --status and --rollback
capy completions zsh # print the script that completes all this in your shell; also bash and fish
capy doctor          # check what capy needs, when something doesn't work
```

For Tab to know capy's commands, put `eval "$(capy completions zsh)"` at the end
of `~/.zshrc` (bash: the same with `bash` in `~/.bashrc`; zsh needs its
`compinit` first). For fish:
`capy completions fish > ~/.config/fish/completions/capy.fish`.

`capy doctor` prints a line for each thing that capy needs: `✓` is fine, `!`
works but is worth a look, `✗` is broken, and then the exit code is 1. It
changes nothing and uses no network. The page is made for a bug report: it has
no keys, no addresses and nothing of your threads, only the names of your
providers, models and MCP servers.

When you quit, capy prints the command that opens the thread again. Quitting
during a reply leaves the thread running, and the same command goes back to it.
In the TUI, type `/` to see the commands and your skills, and `/help` for the keys.

Type `@` to name a file: a list of the project's files opens and gets shorter
while you type, letters may be left out (`@srcui` finds `src/ui.rs`), and Enter
or Tab puts the path into your message. The list has what git doesn't ignore, up
to 50,000 files. capy reads the file itself when it needs it. A PNG or JPEG is
attached to the message instead.

Ctrl+G opens the message in your editor (`$VISUAL`, `$EDITOR` or `vi`). Save and
close it, and the text is in the input box. If the editor ends with an error, the
box stays as it was.

Type `!` first to run a command yourself, such as `!cargo test`. It runs with
`bash` in the project, in your terminal's environment, outside the sandbox and
without a question, and has no terminal of its own (no `vim` or `sudo`). You see
its output, and the model gets it with your next message; no request is made
before. Esc or Ctrl+C stops it. It can't run during a reply, and `/undo` doesn't
take back what it did. To send a message that begins with `!`, put a blank first.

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
its share. `capy -p` waits for its sub-agents before it answers.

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

### Keys

`/help` shows them too, with all commands.

| Key | What it does |
| --- | --- |
| `Enter` | Send. During a reply the message goes into it |
| `Tab` | During a reply: send the message after it |
| `Shift+Enter, Ctrl+J` | New line. Alt+Enter too |
| `Esc` | Stop the reply, or your own command |
| `Ctrl+C` | Quit. While your own command runs: stop it |
| `↑ ↓` | What you sent before, when the box is empty |
| `PgUp PgDn` | Scroll the conversation, as the mouse wheel does |
| `Ctrl+G` | Write the message in your editor |
| `Ctrl+V` | Attach the image in the clipboard |
| `Ctrl+Z, Ctrl+R` | Undo and redo what you typed |
| `Ctrl+A, Ctrl+E` | To the start or the end of the line |
| `Ctrl+W` | Delete a word |
| `Ctrl+U, Ctrl+K` | Delete to the start or the end of the line |

### What really changed

After a reply that changed files there is a line that doesn't come from the
model:

```
3 files changed  +42 −7 · after the last change: cargo test ✓ · /diff
```

It counts what capy's tools and commands changed in the project, not what you
changed. ✓ and ✗ are about the last command after the last change that looks like
a test, a build or a check; `no test or build ran` says that there was none.
`cargo test | tail -5` is ✗ when the tests failed, although the shell says 0.

Click the line, or type `/diff`, to see the changes in these files since before
the last message that changed something, as the files are now, also while capy
works. `/diff all` goes back to the start of the thread.

### Taking something back

`/undo` takes back your last message, everything after it, and what capy did to
the files because of it. It shows first what will happen and asks. Your message
is in the input box again, to be changed and sent once more. Use it again to go
back further. `/redo` puts everything back, until you send the next message.
Both work after a restart too.

What you wrote yourself stays. A file that you and capy both changed stays whole,
and capy names it, as it does with every file it isn't sure about.

**An edit by hand while a command runs is taken along.** When a file changes
during `cargo test`, nobody can tell who did it, so it counts as the command's.
The question names the command that ran for each file, and `/redo` brings the edit
back.

Not everything can be taken back:

- What went out: a push, a published package, a message, a request to a server.
- Commits, a switched branch, and settings in `.git/config`. The files go back, but
  git stays where it is. A git hook that a command changed goes back.
- Files that git ignores, such as `.env` or `target`, when a command changed them.
  capy names single files that changed, but has no copy. What capy's own file
  tools changed goes back there too.
- Other folders, databases and containers that a command changed, also in folders
  that you opened with `/allow`, and anything that an MCP tool did.
- Files over 10 MB, and commands in a very large folder or your home folder. capy
  says so when that is the reason.
- What a background task wrote while it ran. `/undo` stops the task and names the
  files.
- The cost.

For this capy keeps copies of the files that change, in the thread's folder in
`~/.capy`, and deletes them 7 days after you last used the thread. Commands need
`git` for it, but your project doesn't have to be a repository, and capy doesn't
change yours.

### Long threads and scripts

When a thread gets long, capy replaces what the model has of it with a summary,
by itself (at 400,000 tokens, or 80% of a smaller context window) or on `/compact`.
Everything stays on screen.

`capy -p` denies
anything that would ask for approval unless you pass `--allow-risky`.
`capy --help` lists every flag.

## Documentation

- [CONFIG.md](CONFIG.md): models, keys, your own instructions, skills, MCP servers, threads, updates
- [SANDBOX.md](SANDBOX.md): what commands can reach, opening more, and the limits
- [HEADLESS.md](HEADLESS.md): `capy -p`, output formats and exit codes
- [docs/testing.md](docs/testing.md): running and writing tests
- [docs/release.md](docs/release.md): making a release
- [docs/design/daemon.md](docs/design/daemon.md): design of threads, background processes and updates
- [docs/design/compaction.md](docs/design/compaction.md): design of compaction
- [docs/design/sandbox.md](docs/design/sandbox.md): design of the sandbox

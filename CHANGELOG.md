# Changelog

What a user of capy notices, newest first, in the form of [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Versions follow [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

Nothing has been released yet, so this is what the first version has.

### Added

**In the terminal**

- A conversation with a coding agent that reads, writes and edits files and runs commands. What is risky asks first.
- Claude and DeepSeek models, others with an OpenAI- or Anthropic-compatible API through the config, `/model` to switch,
  and tokens, cost and the context window at a glance.
- Messages while capy works: Enter sends one into the reply, Tab keeps it for afterwards.
- `@` lists the project's files, `!` runs a command of your own, Ctrl+G opens your editor, Ctrl+V attaches an image,
  `/help` shows the keys.
- After a reply a line says what really changed and whether a test ran after that. `/diff` shows it.
- `/undo` takes back a message and what capy did to the files because of it. `/redo` brings it back.
- Sub-agents that look things up in parallel, and commands that go on in the background. `/tasks` shows both.
- The window's title says what the thread does, and capy calls you when you are in another window.

**Threads**

- Conversations are saved and go on in the background when you quit. `capy -c`, `capy -r` and `capy attach` open them
  again.
- A long conversation goes on from a summary, by itself or with `/compact`.
- A provider that is busy or can't be reached is asked again.

**Your own setup**

- Instructions from `AGENTS.md` or `CLAUDE.md`, and for every project from `~/.capy/AGENTS.md`.
- MCP servers and Agent Skills.
- Web search and fetch with a DeepSeek key.

**For scripts, and around it**

- `capy -p` runs one task, with sub-agents too, and prints text, JSON or a stream of JSON. It ends well after a signal.
- `capy doctor` checks what capy needs, `capy completions` prints the script for bash, zsh and fish, and `capy update`
  installs a new release without stopping what runs.

### Security

- Commands and file tools are held in the project by a sandbox of the system, on macOS and Linux. `/allow` opens more.
- Commands don't get the keys and other secrets in capy's environment.
- Updates are installed only with a valid signature.

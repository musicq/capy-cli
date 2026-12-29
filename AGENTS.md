# Working on capy

capy is a coding agent for the terminal, in Rust. The package is `capy-cli`, the program `capy`, for macOS and Linux.

## Build, test, check

```sh
cargo build
cargo test --locked                     # needs no network and no key
cargo test --locked --bin capy session::    # one part; --test daemon is one file of tests/
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
```

All four pass before a commit. After a change to threads, the background process or the updater also run
`scripts/test-upgrade.sh`. Read [docs/testing.md](docs/testing.md) before you write a test: models are scripted
(`CAPY_TEST_LLM_SCRIPT`), and a test waits for something to happen, never for time.

To try it by hand, give it a home of its own and no keys:

```sh
env -i PATH="$PATH" TERM="$TERM" HOME="$(mktemp -d)" CAPY_NO_UPDATE=1 CAPY_TEST_LLM_SCRIPT=script.jsonl target/debug/capy
```

## Where things are

| Place | What |
| --- | --- |
| `src/main.rs`, `src/cli.rs` | The command line, and which part runs |
| `src/session.rs`, `src/session/` | A thread while it is open: turns, approvals, waiting messages, sub-agents, `/undo` |
| `src/agent.rs` | The loop of one turn: a request, its tool calls, the next request |
| `src/llm/` | Providers, models, streaming, retries, and the scripted model |
| `src/tools/` | One file for each tool, and `risk.rs`: which calls ask first |
| `src/sandbox/` | What commands and file tools can reach, on macOS and on Linux |
| `src/thread/` | The journal of a thread on disk |
| `src/undo/` | What changed in the files, and taking it back |
| `src/daemon/`, `src/client.rs`, `src/proto.rs` | Background processes, their clients, and the protocol between them |
| `src/ui/` | The terminal interface; colours only from `theme.rs` |
| `src/headless.rs` | `capy -p` |
| `src/shell.rs`, `src/tasks.rs`, `src/start.rs`, `src/group.rs` | Commands, background tasks, starting any program, and killing it |
| `src/update/`, `install.sh`, `examples/release_manifest.rs` | Updates and signed releases |
| `tests/` | The real binary, with made-up homes |
| `docs/design/` | Why it is as it is. When the code goes another way, change the text in the same commit |

## Style

- Everything is in English: code, comments, commits, what the user reads. Comments are whole sentences that say why, with
  up to 120 columns. The names of tests are sentences.
- Plain words on the screen. An error says what to do about it.
- Every program is started through `src/start.rs`, or on macOS it can get the pipes of another one.
- Journal and protocol stay readable for older and newer versions: new fields are optional
  (`#[serde(default, skip_serializing_if = …)]`), new commands need a capability, unknown records are skipped.
- The window is there in under 0.1 s, and a background process takes 6 to 8 MB. Don't make either worse.
- A new dependency needs a reason in the commit message. `deny.toml` is for known holes in them.
- README.md, CONFIG.md, HEADLESS.md, SANDBOX.md and docs/testing.md change in the same commit as what they describe.
  What a user notices also goes into CHANGELOG.md, below `Unreleased`.
- Small commits: `ui: what it does now`, then two to six lines on why.

## Never

- Touch the real `~/.capy`, or stop a capy that you didn't start. Tests and trials have `HOME` and `CAPY_HOME` in a
  folder of their own.
- Read, print or use an API key, or run tests with `--ignored`: they make real requests, which cost money.
- Use a debugger, `sudo`, or anything that can open a window or ask for a password, also not from inside the sandbox.
  Ask what happens if the sandbox fails: once macOS waited for a password, and no program could start until then.
- Commit a secret. Publish, tag or push without being asked.

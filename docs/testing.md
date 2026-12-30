# Testing capy

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

`cargo test` runs the unit tests in `src/` and the integration tests in
`tests/`, which run the real binary (`target/debug/capy`). Neither needs a
network or an API key.

Tests must never touch the real `~/.capy`. Unit tests get no config file
(`REGISTRY` skips it under `cfg(test)`) and use temporary directories for
anything they write. Integration tests start capy with a cleared environment
and `HOME` pointing at a temporary directory (see `tests/scripted_llm.rs`).

`CAPY_HOME` replaces `~/.capy` for every file capy owns (`src/paths.rs`), so
`CAPY_HOME=$(mktemp -d) capy` is a clean capy for trying things by hand.
`~/.agents/skills` and `~/.claude/skills` still come from `HOME`. Code that
needs a path takes a `paths::Home`, or the two variables' values, so tests
never change the process environment.

## The scripted model: a fake LLM

Setting `CAPY_TEST_LLM_SCRIPT` to a script file adds the model
`test/scripted` to the registry and makes it the startup model, so both
`capy -p` and the TUI use it without flags or a config file. It replays the
script instead of calling a server. Without the variable the model does not
exist and is never listed.

```sh
CAPY_TEST_LLM_SCRIPT=script.jsonl capy -p "what is in this folder?" --output-format json
```

The model needs no key, accepts images (`vision`), has no effort levels, and
has fixed test prices so cost estimates are predictable: $1 input, $2 output,
$0.10 cache read and $1.25 cache write per million tokens. `/config` shows the
script path as its endpoint. Picking it in `/model` is not saved to
`config.toml`.

### Script format

JSON Lines. Each line is one model request, taken in order. Blank lines and
lines starting with `#` are skipped. Unknown fields are errors, so typos fail
at once.

```jsonl
# request 1: the model lists the workspace
{"expect":{"last_user_text":"what is in this folder?"},"events":[{"text":"Let me look."},{"tool_call":{"id":"call_1","name":"ls"}},{"tool_args":"{\"path\":\".\"}"},{"usage":{"input":100,"output":20}}]}
# request 2: capy sends the ls output back
{"expect":{"tool_results":["call_1"],"tool_result_contains":"notes.txt"},"events":[{"pause_ms":200},{"text":"It has notes.txt."}]}
```

A line has these fields, all optional:

| Field | Meaning |
| --- | --- |
| `events` | What the request streams, in order (below). |
| `stop` | The reply's stop reason: `end_turn`, `tool_use`, `max_tokens`, `model_context_window_exceeded`, `refusal`, or any other string (kept as is). Default: `tool_use` if the reply has tool calls, else `end_turn`. |
| `error` | End the request with an error instead of a reply, after the events: `{"status": 529, "message": "overloaded"}`. With `status` the error is treated like a server's: one that may pass (529, 429, 5xx) is asked again, so the next line answers the same request ([retries.md](design/retries.md)), and others end the turn (`test returned 403 Forbidden: …`). `retry_after` adds the server's wait in seconds. Without it, `message` is the error as is, like a connection that fails mid-stream. Not together with `stop`. |
| `agent` | The title of the sub-agent this request belongs to. Without it the line is for the thread itself. |
| `expect` | Checks on the request capy sends (below). A failed check ends the request with an error that says what differed. |

`{}` is a valid line: an empty reply that ends the turn.

**Sub-agents.** They run at the same time as the thread that started them and
as each other, so "the next line" would depend on timing. Each conversation
therefore takes its own lines in order: the thread those without `agent`, and a
sub-agent those with its title. Lines of different conversations may stand in
any order. Two sub-agents with the same title share their lines.

```jsonl
{"events":[{"tool_call":{"id":"a1","name":"agent","arguments":{"title":"Find callers","prompt":"…"}}}]}
{"events":[{"text":"It looks for the callers."}]}
{"agent":"Find callers","events":[{"wait_for_file":"/tmp/x/go"},{"text":"There are none."}]}
```

**Events.** Each is an object with one key.

| Event | Meaning |
| --- | --- |
| `{"text": "…"}` | A text delta. Consecutive text deltas form one text block of the reply. |
| `{"thinking": "…"}` | A thinking delta. Consecutive ones form one thinking block (no signature). |
| `{"tool_call": {"id": "…", "name": "…", "arguments": {…}}}` | A tool call starts. Give `arguments` whole here, or leave it out and stream it with `tool_args`. |
| `{"tool_args": "…"}` | A piece of the last tool call's arguments, as JSON text. The pieces are joined and parsed when the reply ends: nothing is `{}`, text that is not JSON stays a string (as with a real model, the tool then reports the error). |
| `{"pause_ms": 500}` | Wait before the next event. A cancelled turn (Esc, Ctrl+C) ends the pause at once. |
| `{"wait_for_file": "/tmp/x/go"}` | Wait until this file exists. The test creates it when it has seen what it waits for, so it does not depend on timing. A cancelled turn ends this at once too. |
| `{"usage": {"input": 0, "output": 0, "cache_read": 0, "cache_write": 0}}` | A usage delta, as the adapters report it. Missing counts are 0. |

The reply that capy stores is assembled from the events, in their order.

**Expectations.** All are optional; each one given must hold.

| Field | Holds when |
| --- | --- |
| `last_user_text` | The text of the last user message (its text parts joined) equals this. |
| `last_user_contains` | That text contains this. |
| `tool_results` | The ids of the tool results after the last assistant message, in order, equal this list. |
| `tool_result_contains` | One of those tool results contains this. |
| `system_contains` | The system prompt contains this. |
| `tools` | Every tool named here is offered. An empty list: no tool is. |
| `messages` | The history has this many messages. |
| `max_tokens` | The request asks for this many output tokens at most. |

**Errors.** They end the request, so the turn fails with the message (exit 1
in `capy -p`):

- the script cannot be read or a line does not parse:
  `CAPY_TEST_LLM_SCRIPT /path/script.jsonl: line 2: …`. Every request reports it.
- the script has run out: `CAPY_TEST_LLM_SCRIPT /path/script.jsonl: no step left for request 3 (the script has 2)`.
- an expectation failed: `scripted request 2 (line 4): expected tool results ["call_1"], got []`.

`CAPY_TEST_LLM_WINDOW=20000` gives the model a context window of that many
tokens. Without it the size is unknown, as for a custom model without
`context_window`.

`CAPY_TEST_LLM_RETRY_MS=50` makes every wait before another try 50 milliseconds
long, unless the script's `retry_after` is longer. Without it the waits are the
real ones. It only works together with `CAPY_TEST_LLM_SCRIPT`.

`CAPY_TEST_PATIENCE=30` makes every limit of the record for `/undo` that many
times longer. On a busy machine git may need more than the 4 seconds that a
command waits for it. The command then runs without a record, and the result
says `at least`: right for a user, but not for a test of what is recorded. Unit
tests have it by themselves. It only works together with `CAPY_TEST_LLM_SCRIPT`.

`CAPY_TEST_PANIC` makes the TUI panic when F12 is pressed: in its `loop`, in the
middle of a `draw`, `twice` (again while the first one is cleaned up), or in a
`task` beside it. It only works together with `CAPY_TEST_LLM_SCRIPT`, and without
both F12 does nothing.

The position in the script is kept in memory, per process. A second process
(another `capy -p`, a restarted daemon) starts again at the first line, so
give each process its own script.

### In-process tests

Unit tests in the crate do not use the variable (the environment is shared by
tests running in parallel). They create a model with its own script instead:

```rust
let model = crate::llm::scripted::model(r#"{"events":[{"text":"hi"}]}"#)?;
let model: &'static Model = Box::leak(Box::new(model));
// pass it to agent::run_turn, a Session, …
```

Each call gets a fresh id (`test/scripted-N`), so tests never share a script.
`vision`, `efforts`, `effort`, `price`, `max_tokens` and `context_window` can be changed before leaking; `id`
cannot (it finds the script). `scripted::consumed(model)` says how many
requests have taken a step.

## Undo

`/undo` decides which files go back, so a mistake there loses somebody's work.
Two tests make random threads, with edits by capy's tools, by commands and by
hand, and with undos in the middle, and compare with a log of their own that
knows who wrote each line. The suite runs a small number of them. After a change
in `src/undo/`, run many:

```sh
CAPY_UNDO_THREADS=400000 cargo test --release --bin capy undo::rule   # in memory
CAPY_UNDO_DISK=300 cargo test --release --bin capy undo::recorder     # real files, real git
CAPY_UNDO_DISK=411..412 cargo test --bin capy undo::recorder          # one of them that failed
```

`random_threads_do_lose_lines_without_the_check` shows that the first one finds
something: the same threads lose lines when the check is off.

Commands of a test that has a project of its own (`session/tests/undo_files.rs`)
run in that project, never in this checkout.

## The daemon

Threads run in a background process (`capy daemon`, see `docs/design/daemon.md`).
`capy -p` hosts its thread itself; with `CAPY_DAEMON=1` it uses a daemon too and
waits for it there, which is how most tests start one. `CAPY_NO_DAEMON=1` turns
daemons off. The tests are in these places:

```sh
cargo test --test daemon         # real daemons and `capy -p` clients, on sockets
cargo test --test thin_client    # the TUI in a pseudo-terminal, attach, stop, --detach
cargo test --bin capy client::   # reconnecting: broken pipes and a daemon played by the test
cargo test --bin capy daemon::   # protocol, handshake, files, lifetime policy
cargo test --bin capy ui::daemon # several TUIs on one thread, in process
```

`tests/daemon.rs` gives every test its own `CAPY_HOME` directly under `/tmp`:
a socket path may have at most 103 bytes on macOS, and the usual temporary
directory is too deep. Its `Sandbox` kills the daemons a test leaves. Hold a
reply with `wait_for_file` rather than `pause_ms`, so a test doesn't depend on
how fast the machine is. `run/<id>.json` follows the thread's state with a short
delay, so wait for a state there rather than checking it once.

`tests/thin_client.rs` is the terminal for the TUI: it reads what capy draws into
a grid of characters (`Screen`), types keys and waits for text to show up. A
script that a test writes has to run in `dash` as well as in macOS's `sh`.

These variables shorten the daemon's waiting times
(milliseconds):

| Variable | Default | Waits for |
| --- | --- | --- |
| `CAPY_DAEMON_LINGER_MS` | 10 minutes | a client to come back, when idle |
| `CAPY_DAEMON_FIRST_CLIENT_MS` | 30 seconds | the client that started it |
| `CAPY_DAEMON_APPROVAL_MS` | 24 hours | someone to answer an approval |
| `CAPY_DAEMON_WRITE_MS` | 5 seconds | a client to take a write |
| `CAPY_DAEMON_PREFLIGHT_MS` | 3 seconds | another version's answer to `--preflight` |
| `CAPY_DAEMON_RECHECK_MS` | 5 minutes | the next look at `current`, or another try of a version that failed |

By hand, with a throwaway home:

```sh
export CAPY_HOME=$(mktemp -d /tmp/capyXXXX) CAPY_TEST_LLM_SCRIPT=script.jsonl
capy                             # say something, quit
capy -c                          # the same daemon, still warm
cat $CAPY_HOME/run/*.json $CAPY_HOME/logs/daemon.log
capy threads stop ID             # end one daemon
# End all daemons of this home, not of others
sed -n 's/.*"pid":\([0-9]*\).*/\1/p' $CAPY_HOME/run/*.json | xargs kill
```

### Daemon upgrades

An idle daemon becomes the version of its newest client in the same process
(`src/daemon/upgrade.rs`). The tests are in `tests/daemon/upgrade.rs`. With only
one capy at hand, `cargo test` uses a shell script as the "next version": it
claims to be 0.99.0 when asked and then runs the same binary. That covers the
switch, but not what two versions do with each other. For that:

```sh
scripts/test-upgrade.sh
```

It builds a second capy with `CAPY_VERSION_OVERRIDE=0.99.0` in `target/next` (the
variable is read by the compiler, not by capy) and runs all upgrade tests with
that binary, including the ones `cargo test` ignores. Run it after changes to
`src/daemon`, `src/session/handover.rs`, `src/proto.rs` or the updater. CI
runs it after `cargo test`.

### Updates by hand

`scripts/mock-update.sh` goes through an update the way a user does: it builds
two versions with a signing key of its own, serves them on 127.0.0.1 the way
GitHub Releases does, installs the older one with `install.sh` and opens it.
Click its update label or type `/update`, also while a reply is still running.

```sh
scripts/mock-update.sh                      # 0.1.0 → 0.2.0, a scripted model that counts slowly
scripts/mock-update.sh 0.1.0 0.3.0          # other versions
MOCK_REAL_MODEL=1 scripts/mock-update.sh    # your model: its key must be in the environment
MOCK_PREPARE_ONLY=1 scripts/mock-update.sh  # only serve, and print how to start capy
```

Everything is in `target/mock-update`, with a `HOME` of its own: `~/.capy` and
`~/.local/bin/capy` aren't touched. The first run takes a few minutes (two
release builds). CI doesn't run it: try it after changes to `src/update`,
`install.sh` or the update label. GitHub's release workflow and its key are not
covered ([release.md](release.md)).

## Linux and macOS

GitHub (`.github/workflows/ci.yml`) checks every push to `main` or to a
`claude/` branch and every pull request on Linux (x86_64) and macOS (arm64):
format, lints, `cargo test` and `scripts/test-upgrade.sh`. The same by hand:

```sh
cargo fmt --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
scripts/test-upgrade.sh
```

Another workflow (`advisories.yml`) looks for known holes in the dependencies when
they change, and once a week. A finding that doesn't matter here is accepted in
`deny.toml`, with the reason.

The sandbox is tested in `tests/sandbox.rs`, `tests/daemon/sandboxed.rs` and
`src/sandbox/tests.rs`. None can start inside another sandbox. The tests then
print `not tested: …` and pass, so look for that before you trust a run.

Every test that can't check something on a computer says it that way
(`tests/shared/not_tested.rs`): the line is there without `--nocapture` too, and
CI lists them in the summary of each job. `CAPY_TEST_MUST_SANDBOX` names the kinds
of sandbox that have to work, with blanks between them (`bubblewrap`,
`old-landlock`, `landlock`, `sandbox-exec`); one that doesn't start fails the
tests then. CI sets it, so a sandbox that stopped working can't look like a
computer that has none.

A command can't tell a test which process it is: in bubblewrap processes have
numbers of their own, and `$$` is somebody else's outside. Look for its command
line (`tests/shared/processes.rs`).

On Linux these tests run once with each way that works on the machine. The real
binary takes the one that `CAPY_TEST_SANDBOX` names, only together with a
scripted model: `landlock` (from Linux 7.1 on), `old-landlock`, `bubblewrap` or
`none`. A container shows the four cases, with bubblewrap installed in it:

| Docker | What works |
| --- | --- |
| as it is | Landlock, if the host's kernel has it |
| `--security-opt seccomp=unconfined --security-opt systempaths=unconfined` | all |
| the same, with a seccomp profile that refuses the system calls 444 to 446 | bubblewrap |
| Docker's own profile without these three | none |

It has the kernel of its host, so it doesn't show an older one, nor Ubuntu's
AppArmor rule against bubblewrap. Run the tests as a user with `umask 022`: capy
refuses a home that others can write to.

The tests with ssh keys make their own keys and agents. They must never meet the
agent of whoever runs them, so facts and environment in them name only theirs.

A test of the sandbox must be harmless **if the sandbox fails**. Never let one do
something that could open a window of the system or ask for a password: attach a
debugger, `sudo`, `launchctl submit`, `osascript`, `security` with a prompt.
Once a debugger was tried on a process outside, macOS asked for a password, and
until somebody answered, no program that isn't Apple's could start on that Mac.
Ask in a way that shows nothing instead, such as whether a service can be looked
up, or leave it untested and say so.

Two differences that tests have failed over:

- The temporary directory has a short path on Linux and a long one on macOS, so
  text with a path in it wraps differently. `TMPDIR=/tmp cargo test` shows on a
  Mac what depends on that.
- In the moment a process becomes another program (`exec`), Linux shows it
  without a command line, so `ps` doesn't find it by that. To check that a
  command runs, wait for the last program in the chain (`is_asleep` in
  `src/shell.rs`), not for the shell that starts it.

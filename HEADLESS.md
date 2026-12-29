# Headless mode: `capy -p`

`capy -p "task"` runs one task to completion without the TUI and prints the
result, so scripts and other agents can drive Capy. It uses the same system
prompt, tools and models as the TUI. It does not write input history or the
config file, and it never puts the terminal into raw mode. Without `-p`, capy
needs a terminal on stdin and stdout: anywhere else it says so and exits with 2.

```sh
capy -p "what files are in src? answer in one line"
cat build.log | capy -p "why did this fail?"
capy -p < task.txt
capy -C ~/code/app -p "fix the failing test" -m anthropic/claude-opus-5-5 --effort high
capy -p "summarise the last commit" --output-format json | jq -r .result
```

## Flags

| Flag | Meaning |
| --- | --- |
| `-p`, `--print [PROMPT]` | Run headless. Without PROMPT, or with `-`, the prompt is read from stdin. With a PROMPT and piped stdin, stdin is appended to the prompt inside a `<stdin>` … `</stdin>` block. |
| `-m`, `--model <provider/id>` | Model for this run. It is not saved. Without it: the config's `model`, or [the first with a key](CONFIG.md). An unknown name is an error that lists the valid ones. |
| `--effort <level>` | Thinking effort. It must be a level the model offers. The default is the config's `effort` when the run uses the config's model, otherwise the model's default. |
| `--output-format text\|json\|stream-json` | What goes to stdout (see below). The default is `text`. |
| `-C`, `--cd <dir>` | Change into `dir` before anything else. It becomes the working directory and the project. This also works without `-p`. |
| `--allow-risky` | Run actions that would ask for approval in the TUI. The [sandbox](#the-sandbox) stays on. |
| `--allow <WHAT>` | Open something for this run: a path for reading, `ssh`, `gpg`, `gh`, `keychain`, `docker`, `clipboard`, `apps`, or `'$NAME'` for a variable. Can be repeated. |
| `--allow-write <PATH>` | Open a path for reading and writing. Can be repeated. |
| `--no-sandbox` | Run without the sandbox. |
| `--max-turns <n>` | Stop with an error before model request `n + 1`. |
| `--verbose` | In text mode, print progress on stderr: tool calls as one-liners, their result summaries, text the model writes alongside tool calls, how each sub-agent ended, and at the end what changed in the files. |
| `-c`, `--continue` | Continue the newest thread of the project instead of starting a new one. If the project has none, the run starts a new thread and stderr says so. |
| `-r`, `--resume <ID>` | Continue the thread with this id, or a unique prefix of it (as `capy threads` shows them). An unknown or ambiguous id, or no id at all, is a usage error. |
| `--detach` | Run the task in a background process, print the thread's id and exit (see [Detached runs](#detached-runs)). |
| `-V`, `--version`, `-h`, `--help` | |

Every run is a thread, saved like a TUI conversation (see `[threads]` in
[CONFIG.md](CONFIG.md)), so `capy -p "next step" -c` picks up where the last
run, or the last TUI session, in this project left off, and the TUI can
`capy -c` into a headless run. A continued run keeps the thread's system
prompt and skills, and its model and effort unless `-m` or `--effort` says
otherwise. If the thread is open in a TUI or still has a background process, the
run takes place there and the window shows it. While a reply is running, or if
the other capy runs without background processes, the run is refused with exit
code 1.

Without `-p`, `capy "fix the failing test"` opens the TUI and sends the message
there, also with `-c` and `-r`. `-m` and `--effort` count for that thread, and
aren't saved either. Only the TUI refuses one word alone: `capy thread` is more
likely a mistyped command (exit code 2); `capy -- thread` sends it. Behind `-c`
or `-r` there can't be a command, so `capy -c continue` is sent. The other
headless flags need `-p`: without it, `capy --verbose` is a usage error.

When stdin is not a terminal and a prompt is given, Capy reads stdin to the
end before starting. If the caller's stdin is a pipe that never closes, pass
`< /dev/null`. After two seconds stderr says what Capy is waiting for:
`capy: waiting for stdin to end; without input for the prompt use < /dev/null`.

## Watching a run

A run is an ordinary live thread. `capy threads` lists it, and
`capy attach ID` opens it in a TUI while it runs:

```sh
capy threads --json | jq -r '.[] | select(.state == "running") | .id'
capy attach 0193c4a27f1e
```

The run stays in the `capy -p` process: Ctrl+C there stops it, and nothing is
left behind when it ends. This needs background processes to be allowed and
threads to be saved (`[daemon]` and `[threads]` in [CONFIG.md](CONFIG.md)).

## Detached runs

`--detach` starts the task in a background process, prints the full id of its
thread and exits with 0 as soon as the task has been accepted:

```sh
id=$(capy -p --detach "fix the failing test")
capy threads                  # running, or no state once it is done
capy attach "$id"             # watch it, or read the result
capy threads stop "$id"       # stop it
capy -p --resume "$id" "summarise what you did"   # once it is done
```

With `--output-format json` or `stream-json` the output is one line:

```json
{"type":"detached","thread":"0193c4a2-7f1e-7b3c-9d2e-4f5a6b7c8d9e"}
```

The process ends with the task. Approvals are decided as in any other headless
run. If background processes are turned off or threads aren't saved, `--detach`
is a usage error.

## Sub-agents

As in the TUI, the model can hand broad questions to sub-agents, which search
and read at the same time and can't change anything. The run waits for them:
when the model ends its reply while some still work, it goes on with their
reports, and the last reply is the result. Whatever ends the run ends them too.
Commands can't run in the background here.

## Long runs

A run compacts by itself when the conversation gets long, like the TUI ("Long
threads" in [CONFIG.md](CONFIG.md)). `--verbose` prints a line for it,
`stream-json` has an event. `-p "/compact"` doesn't do it: no built-in command
works with `-p`.

## Approvals

No one can answer an approval question in a headless run. So every call that
would ask in the TUI is **denied**, unless you pass `--allow-risky`. This
covers risky commands such as `git push` and `rm -rf`. stderr gets a note:

```
capy: denied bash: pushes to a remote (use --allow-risky)
```

In the TUI, a denial ends the turn so you can say what to do instead. Here
the run continues instead. The model is told that the action can't be
approved in this run, so it can try another way or finish by explaining what
you need to run yourself. After 8 denials the run stops with an error.

## The sandbox

A run has the same [sandbox](SANDBOX.md) as the TUI, and nobody to open more. What
you opened for the project or for good counts here too; `--allow` and
`--allow-write` open more for one run. Edits outside the project need
`--allow-write`; `--allow-risky` doesn't cover them.

stderr says what was closed, once for each thing, and what is open:

```
capy: open besides this project: ~/code/shared (write), ssh
capy: closed: ~/.taskly/token is outside this project (use --allow ~/.taskly/token)
capy: hidden from commands: $STRIPE_TEST_KEY (use --allow '$STRIPE_TEST_KEY')
capy: warning: no sandbox, commands can reach all your files
```

On Linux without Landlock and bubblewrap the last line gives the reason and what
helps: `capy: warning: No sandbox: …`.

The exit code doesn't change: a run that got by without it has succeeded.

## Exit codes

| Code | Meaning |
| --- | --- |
| 0 | Success |
| 1 | Model, API or runtime error, including a missing API key (found before the run makes a thread or adds to one), `--max-turns` being reached, a reply that was cut off because the context window is full, and a conversation that is too long even after it was compacted |
| 2 | Usage error: bad flags, unknown model or effort (also in the config file, when the run would use it), empty prompt, `-C` not a directory, or a [mistake in the config file](CONFIG.md#mistakes-in-this-file) |
| 130 | Interrupted with Ctrl+C (SIGINT). The running turn is cancelled and a running bash command is killed, as with Esc in the TUI. |
| 143 | The same after SIGTERM: `kill`, `timeout`, a CI job that takes too long |
| 129 | The same after SIGHUP: the terminal was closed. With `nohup` the run goes on |

After one of these signals `json` and `stream-json` still end with the result
object. Capy then stops its MCP servers, so it can take a moment longer to exit.
A second signal, or six seconds, ends it at once; commands and MCP servers are
killed then too. If the run takes place in another process, that one cancels the
turn and goes on. A signal that comes before stdin was read to its end just ends
Capy, without a result.

Errors and config warnings go to stderr as `capy: …`, and so does each wait for
a busy or unreachable provider:
`capy: Claude is overloaded; next try in 10 s (3 of 10)`. In text mode, stdout
holds only the final answer, and nothing on failure.

## Output formats

### `text`

The text of the model's last reply, followed by a newline. Thinking is never
printed.

### `json`

One object at the end, on a single line:

```json
{
  "type": "result",
  "result": "src has agent.rs, main.rs, tools.rs, ui.rs …",
  "model": "deepseek/deepseek-flash",
  "effort": "high",
  "turns": 2,
  "tool_calls": 1,
  "agents": 0,
  "usage": { "input": 812, "output": 95, "cache_read": 10240, "cache_write": 0 },
  "cost_usd": 0.000419,
  "duration_ms": 5123,
  "changes": { "files": 3, "added": 42, "removed": 7, "check": { "command": "cargo test", "ok": true } },
  "is_error": false,
  "thread_id": "0193c4a2-7f1e-7b3c-9d2e-4f5a6b7c8d9e"
}
```

- `turns` counts model requests, without those that summarize the conversation (see `compaction` below). `tool_calls` counts the tool calls the model made, including denied ones.
- `agents` is how many [sub-agents](#sub-agents) were started. `turns`, `tool_calls` and `--max-turns` don't count what they do.
- `usage` is in tokens, summed over the run and its sub-agents.
- `cost_usd` is an estimate from list prices, each model's tokens at its own price. It is left out when the prices don't cover every token type used.
- `effort` is `null` for models without effort levels.
- `changes` is what the run changed in the files, as capy recorded it and not as the model tells it: how many files, and how many lines were added and removed. It is left out when no change is known: nothing changed, the thread isn't saved, or capy couldn't record it. With `"at_least": true` something couldn't be recorded, so there may be more.
- `changes.check` is the last command after the last change that looks like a test, a build or a check, and `null` when none ran. `ok` is `true` only when it ended with 0 and a failure would have been seen; `cargo test | tail -5` is `false` when the tests failed. It is `null` when that can't be told, as after `cargo test; ls`, and while the command still runs in the background (then with `"running": true`). With `"changed_files": true` the command also changed or removed files that were there before it, such as a snapshot, so what it said may be about the files before that; new files don't count.
- `thread_id` is the full id of the run's thread, for a later `--resume`. It is left out when the thread was not saved (`persist = false`, or the write failed).
- When `is_error` is `true`, `error` holds the message, e.g. `"stopped: reached --max-turns 3"` or `"interrupted"`. `result` is still the last reply text.

The object is printed for failed and interrupted runs too, and the exit code is
still 1, 129, 130 or 143.

### `stream-json`

One JSON object per line, written as each event happens. The last line is the
result object above.

```json
{"type":"start","model":"deepseek/deepseek-flash","effort":"high","cwd":"/work/app","allow_risky":false}
{"type":"sandbox","state":"on","open":[]}
{"type":"request","turn":1}
{"type":"assistant","text":"Let me look.","stop":"tool_use"}
{"type":"tool_call","id":"call_0","name":"bash","arguments":{"command":"git push"}}
{"type":"approval","id":"call_0","name":"bash","reason":"pushes to a remote","decision":"denied"}
{"type":"tool_result","id":"call_0","name":"bash","is_error":true,"summary":"✗ Denied: capy is running non-interactively …"}
{"type":"request","turn":2}
{"type":"assistant","text":"I can't push from here; run `git push` yourself.","stop":"end_turn"}
{"type":"result","result":"I can't push from here; run `git push` yourself.","model":"deepseek/deepseek-flash", …}
```

| `type` | Fields | When |
| --- | --- | --- |
| `start` | `model`, `effort`, `cwd`, `allow_risky` | Once, first |
| `sandbox` | `state` (`on`, `off`, `off_for_good` or `unavailable`), `open` (a list of `what`, `write`, `until`) | Once, after `start` |
| `access_refused` | `what`, `write` | Something was closed to a call. Once for each thing |
| `request` | `turn` (1-based) | A model request starts |
| `assistant` | `text`, `stop` (`end_turn`, `tool_use`, `max_tokens`, `model_context_window_exceeded`, `refusal`, or the raw reason) | A reply with text arrives. Replies with only tool calls have none. |
| `tool_call` | `id`, `name`, `arguments` (the tool's JSON arguments) | For each call in a reply |
| `approval` | `id`, `name`, `reason`, `decision` (`allowed` or `denied`) | A call needed approval |
| `tool_result` | `id`, `name`, `is_error`, `summary` (the TUI's one-line summary, e.g. `12 lines`, `✗ <first error line>`) | A call finished, failed or was skipped |
| `agent_started` | `id`, `title`, `kind` (`explore`), `model` | A sub-agent starts. What it does isn't printed |
| `agent_ended` | `id`, `title`, `kind`, `state` (`finished`, `failed` or `stopped`), `partial` (it reached a limit, so its report isn't complete), `requests`, `usage`, `duration_ms`, `error` (only of a failed one) | It is over. `usage` is part of the result's |
| `compaction` | `trigger` (`auto`, or `overflow` when the service said that the conversation is too long), `tokens_before`, `tokens_after` (an estimate) | The conversation was replaced by a summary to make room. `--max-turns` doesn't count it, `usage` and `cost_usd` do |
| `retry` | `reason` (e.g. `Claude is overloaded`), `wait_ms`, `attempt`, `of` | The provider is busy or can't be reached, and capy asks again after the wait. It is the same request: no new `request` follows |
| `result` | as in `json` | Once, last |

The full tool output goes to the model but not to the stream. New event types
or fields may be added, so ignore ones you don't know.

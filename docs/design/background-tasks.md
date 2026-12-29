# Talking to capy while it works, and commands in the background

Goal: the user never has to wait for a command to finish before they can talk to the agent.

The session does the work (sections 1 to 5), and clients only show it. Section 6 is what the TUI makes of it.

## 1. Messages during a turn

| Method | The message | Turn ends first |
| --- | --- | --- |
| `turn.steer` | goes into the running turn, before its next model request and after the tool results so far | it starts the next turn, together with the other steers |
| `turn.queue` | waits for the end of the turn | each one is a turn of its own, in order, after the steers |

Idle, both are `turn.send`. `turn.send` during a turn is still `busy`.

A message that waits is in the journal (`message_waiting`) from the moment it arrives. Its `user_message` names it when it
is sent, and `message_taken` says that a client took it back. So it is part of the conversation or it waits, never both.

**Held messages.** When a turn is cancelled or fails, nothing more is sent. What waits is marked `held` and stays until a
client takes it back (`queue.take`), normally into its input box. The same goes for messages that waited when capy was
quit or crashed. Several clients can be attached, so the session keeps them rather than giving them to one that may be
gone.

## 2. Background tasks

`bash` with `background: true` returns a task number at once. The `task` tool reads a task's output or stops it. Approval
is the same as for any command. A task has no time limit unless the call sets one, and at most 4 run at a time in a thread.

Output goes to `threads/<id>/tasks/<n>.log` (`0600`, at most 10 MiB: then the older half goes), and its end stays in
memory. A thread that isn't saved has no log.

`capy -p` doesn't offer this, because nobody is there when a task ends.

**Steering moves the running command.** When a steer arrives while the model waits for a command, the command becomes a
background task: the call returns `Moved to background as task N`, the rest of that reply's calls are skipped, and the
model gets the message. The process isn't touched. A task of its own reads its output from the start, and only the
waiting call goes away. The call itself decides to move, so it can't at the same time finish, time out or be cancelled.
A command gets one second from its start before it is moved, as most are over by then. With 4 tasks running already it
isn't moved, and the steer waits for it (or for a free place). Only shell commands are moved: other tools end soon by
themselves, or at their own limits.

**The end of a task.** The model is told with its next request: number, exit code, time, the last 20 lines. It is a user
message to the model, but says that it comes from capy. When nothing else happens, the end starts a turn, 250 ms later, so
that tasks that end together share it.

| The task | starts a turn | the model is told |
| --- | --- | --- |
| finished, failed, or hit its time limit | yes | yes |
| stopped by the user, or by quitting capy | no | with the next request |
| lost in a crash | no | with the next request |
| stopped by the model | no | it knows |
| ended before its turn was cancelled or failed | no | with the next request |

After 20 such turns in a row without a word from the user, the end of a task starts no more: a model that keeps starting
tasks would otherwise go on, and cost money, for ever. The user is told once, with a `notice`.

## 3. Stopping

Every command is the leader of its own process group, and stopping it means the group. A process that starts a session of
its own (`setsid`, a daemon) escapes, except in bubblewrap, where all of it ends with the first process. The group only
gets signals while its leader hasn't been waited for, so the id can't belong to a stranger.

On macOS a SIGKILL to a group misses a child that is being forked in that moment, and it would run on. So a group that
was killed gets a second one when its leader has exited and before it is waited for (`src/group.rs`). A command that
ended by itself gets none: what it left in the background on purpose stays.

| What | How |
| --- | --- |
| Esc, the time limit of a command the model waits for | SIGKILL at once |
| `task.stop`, a task's time limit, quitting, `capy threads stop` | SIGTERM, and SIGKILL after 2 seconds if any of it is left |

ffmpeg, for example, finishes its file on SIGTERM. Esc stops the turn and the command it waits for. Background tasks go on.

**A command that asks on the terminal** (`sudo`, `ssh`, `git push` for a password). A background process has no terminal, so
such a command fails by itself. Without one (`capy -p`, `[daemon] enabled = false`) capy's terminal is there, but isn't the
command's: the kernel suspends whatever reads from it, for ever. capy gets a SIGCHLD then, sees that the command was
suspended by SIGTTIN or SIGTTOU, and stops it at once. The model is told that nobody can answer there.

## 4. Lifetime

- A task belongs to its thread and lives in the thread's process. The background process stays while a task runs, with or
  without a client (unless the thread isn't saved: nobody could come back to it).
- Without a background process, quitting capy stops the tasks. So does ending the background process. The TUI asks before
  it does that, and refuses `/new`, `/resume` and `/update`, which would do the same.
- After a crash the state is `unknown`: the command may have finished, died, or still run. capy tells the model to check
  before it repeats anything, and never signals a pid from before.
- The process never switches to another version while a task runs. It does afterwards.

## 5. Protocol

All additive, protocol version 1. A daemon that has it announces the capabilities `waiting` and `tasks`; an older one
answers `unknown_method`. Older clients skip the events, and see the message about a finished task as a user message.

| Method | Params | Result / errors |
| --- | --- | --- |
| `turn.steer`, `turn.queue` | as `turn.send` | `{waiting: id}`, or `{turn}` when it was sent at once. Errors: `no_vision`, `skill_failed`, `upgrading`. Deduplicated by `client_msg_id` |
| `queue.list` | | `{messages: [{id, mode: "steer" or "queue", shown, held}]}`, in the order they will be sent, held ones first |
| `queue.take` | `id` | `{text, images}` as it was sent. `stale` when it was sent already. Can be repeated |
| `task.list` | | `{tasks: [task]}`: all that run and the last 20 that ended |
| `task.output` | `id` | `{task, output}`, the last 30,000 characters. `stale`: no such task |
| `task.stop` | `id` | `{task}` at once; `task_ended` follows when it is gone |

A task is `{id, command, call_id, state, exit_code?, stopped_by?, started_ms, elapsed_ms?, tail}`. `state` is `running`,
`finished`, `stopped` or `unknown`; `stopped_by` is `user`, `model`, `limit` or `quit`; `finished` without an `exit_code`
was killed by a signal from elsewhere.

| Event | Durable | Data |
| --- | --- | --- |
| `queue_changed` | no | `messages`, all of them |
| `task_started`, `task_ended` | yes | `task` |
| `user_message` | yes | gains `waiting` (the id it waited under) and `tasks` (it isn't the user's: it tells the model how these ended) |
| `tool_started` | no | `call_id`. The call runs from here on, after an approval if it needed one |

The turn in progress in `synced` gains `tool` (`call_id`, `elapsed_ms`), so that a client that attaches later shows the same
time.

The snapshot gains `queue` and `tasks`, `daemon.status` and `capy threads --json` gain the number of `tasks` that run.
Output isn't pushed: a client that shows it asks `task.output` again.

New journal records: `message_waiting`, `message_taken`, `task_started`, `task_ended`. Older versions skip them.

## 6. The TUI

Code: `ui/waiting.rs` and `ui/tasks.rs`.

- While a reply runs, Enter steers and Tab queues; the input box's bottom border says so. In the command palette its own keys
  win. The TUI also sends `turn.steer` when it thinks that nothing runs: a finished task may have started a turn just then.
- What waits is listed above the input box, at most five messages, and never so many that the messages above get less than
  three rows. Up in an empty box takes the last one back, before it goes through the history.
- `held` messages come back into the input box by themselves, in their order, above a draft that is there. With them come
  their images. While the command palette is open the box shows nothing, and they are there when it closes.
- A shell command that runs shows its time, from `tool_started`.
- The top border says how many tasks run, with the time if it is one. It is left of the token count and gets shorter when
  there isn't room for both; when even that doesn't fit, the token count goes.
- A task that ended is a line of its own, from `task_ended`. The `user_message` that tells the model isn't shown.
- `/tasks` (also while a reply runs) lists them, and Enter shows the output of one. An open page asks again every second.
  Only the page of a task has a key to stop it. The page of a task that runs is as tall as there is room for from the
  start, and stays so when the task ends: output that comes in doesn't move it. Opened after the end it fits its text.
- Ctrl+C asks when it would stop a task: in a TUI that hosts the thread itself, or when the thread isn't on disk. Ctrl+C
  again quits.
- With a background process without `waiting`, a message has to wait for the reply as before, and capy says why. Without
  `tasks`, `/tasks` says so.

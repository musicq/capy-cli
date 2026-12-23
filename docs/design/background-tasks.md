# Talking to capy while it works, and commands in the background

Goal: the user never has to wait for a command to finish before they can talk to the agent.

This describes the engine: session, protocol, tools. The TUI doesn't offer any of it yet; it only has to cope with the
new events, and refuses `/update` while a task runs in its own process.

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
tasks would otherwise go on, and cost money, for ever.

## 3. Stopping

Every command is the leader of its own process group. Esc, a timeout, `task.stop` and `capy threads stop` kill the group
(SIGKILL). A process that starts a session of its own (`setsid`, a daemon) escapes. The group is only killed while its
leader hasn't been waited for, so the id can't belong to a stranger.

Esc stops the turn and the command it waits for. Background tasks go on.

## 4. Lifetime

- A task belongs to its thread and lives in the thread's process. The background process stays while a task runs, with or
  without a client (unless the thread isn't saved: nobody could come back to it).
- Without a background process, quitting capy stops the tasks. So does ending the background process.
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

The snapshot gains `queue` and `tasks`, `daemon.status` and `capy threads --json` gain the number of `tasks` that run.
Output isn't pushed: a client that shows it asks `task.output` again.

New journal records: `message_waiting`, `message_taken`, `task_started`, `task_ended`. Older versions skip them.

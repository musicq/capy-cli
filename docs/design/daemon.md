# Capy daemon, thin TUI, and updates that never interrupt a thread

Status: design, not implemented. Written against `main` at `dce559f`, with the
`musicq/mcp` and `musicq/print-mode` branches read for intent.

## 0. Summary

**Goal.** The TUI becomes a thin client. A background process owns the agent
loop, tools, MCP servers and the conversation. Updating capy never interrupts
a running thread.

**The main decision: one daemon per thread, not one per user.** Each thread is
hosted by its own small background process (`capy daemon`, the same binary).
There is no central server. Threads are found through files under `~/.capy`.

This is a deliberate departure from the opencode model (one shared server).
Section 5 compares the options. The short reason:

- A thread is idle between turns. If the unit of upgrade is the thread, every
  daemon has a natural moment to replace itself: when its turn ends. No drain,
  no blue/green handover between processes, no starvation by other threads.
- Today's code assumes one session per process in many places: tools resolve
  paths against the process working directory (`tools::WORKSPACE_DIR = "."`),
  API keys come from the process environment (`llm/http.rs`), the model
  registry and the MCP set are process-wide statics (`llm::REGISTRY`,
  `mcp::MCP`). A per-thread daemon keeps all of that true. A shared daemon
  would need every one of them rewritten first.

**Guarantees** (defined precisely in section 5.6):

| # | Guarantee |
| --- | --- |
| G1 | A turn that has started finishes in the process and version that started it. No update, client restart or client crash stops a model stream, a tool call or a bash command. |
| G2 | Restarting or updating the client never affects the thread. The new client reattaches and shows the same conversation, including a reply that is streaming. |
| G3 | The daemon moves to a new version only at an idle point of its thread (no turn, no pending approval), by replacing its own process image with `exec`. Same pid, same socket, same lock. |
| G4 | stdio MCP server processes survive that switch (same pid, same pipes), best effort: a server that cannot be adopted is restarted, and the thread is idle when that happens. |
| G5 | Every completed step of a turn is on disk before clients see it. After a daemon crash or a reboot the thread can be resumed up to the last completed step. |
| G6 | Secrets (API keys, tokens, environment values) are never written to the journal, logs, protocol messages or handover state. |

**What is traded away**

- Old and new versions coexist: a thread in a three-hour turn stays on the old
  daemon for three hours. The protocol must stay compatible across one bump.
- Client connections drop for about 100 ms when a daemon replaces itself.
  The thread is idle then, so nothing is streaming.
- No shared state between threads (MCP servers are per thread, as today).
- A daemon crash still interrupts the turn it was running. It is recoverable,
  not invisible.

**Phases** (section 10): 1a engine extraction, 1b persistence and resume,
2 protocol and daemon process, 3 thin TUI by default, 4 releases and
self-update, 5a daemon upgrade at idle, 5b MCP server adoption.

## 1. Process model

### 1.1 Processes

```
 terminal A                 terminal B                 another agent
┌────────────┐             ┌────────────┐             ┌────────────────────┐
│ capy (TUI) │             │ capy (TUI) │             │ capy -p "task"     │
│ client     │             │ client     │             │ client and daemon  │
└─────┬──────┘             └─────┬──────┘             │ in one process;    │
      │ run/<T1>.sock            │ run/<T2>.sock      │ exits when done    │
┌─────▼──────────────┐     ┌─────▼──────────────┐     └─────────┬──────────┘
│ capy daemon (T1)   │     │ capy daemon (T2)   │               │ run/<T3>.sock
│ cwd = workspace 1  │     │ cwd = workspace 2  │       a TUI can attach
│ agent loop, LLM    │     │ …                  │       and watch
│ tools, approvals   │     └────────────────────┘
│ MCP clients        │
│  ├─ bash children  │     ~/.capy/threads/<T>/journal.jsonl    durable
│  └─ MCP servers    │     ~/.capy/run/<T>.{sock,lock,json}     live daemons
└────────────────────┘
```

- **Scope:** one daemon per thread. Its working directory is the thread's
  workspace root and its environment is the environment of the client that
  started it. Tools, the prompt snapshot, `REGISTRY` and MCP keep working as
  they do now.
- **Same binary.** `capy daemon` is a hidden subcommand. No second executable
  to ship or keep in sync.
- **Three ways to run the engine**, all through the same protocol:
  1. *Background daemon*: spawned by a client, detached, serves a socket.
  2. *Embedded in `capy -p`*: the `-p` process is the thread's daemon and its
     own client. It still takes the lock and serves the socket, so a TUI can
     attach and watch. It exits when the task ends.
  3. *Embedded in the TUI*: the fallback when a background daemon cannot be
     used. The client talks to the engine over an in-memory pipe
     (`tokio::io::duplex`) instead of a socket.

### 1.2 Autostart

`capy` (TUI) starts a daemon right away, so MCP servers warm up while the user
types, like today.

```
client                                   daemon
  │ choose thread id (new: UUIDv7)
  │ try connect run/<id>.sock ── ok ──► attach to the existing daemon
  │      │ ENOENT / ECONNREFUSED
  │ spawn `capy daemon --thread <id> [--new]`
  │   cwd = workspace root, env = client env,
  │   setsid, stdin = /dev/null, stdout = a pipe,
  │   stderr = logs/daemon.log
  │ connect when it closes its stdout, which says
  │ that it is ready, and with backoff until then
  │ (10 ms … 250 ms, 10 s total)
  │                                        take run/<id>.lock (flock, exclusive)
  │                                        │ lost the race → exit 75, the other
  │                                        │ daemon serves both clients
  │                                        unlink stale socket, bind, listen
  │ ◄──────────── hello / welcome ────────
```

- The client spawns with `std::process::Command`, `pre_exec(setsid)` and a
  reaper thread (`child.wait()`), so there is no zombie and closing the
  terminal does not signal the daemon. The daemon ignores `SIGHUP` and
  `SIGINT`.
- Resuming a thread spawns the daemon with the working directory set to the
  thread's recorded workspace root, not the client's. A missing directory is
  an error shown to the user.

### 1.3 Single instance

`run/<id>.lock` is held with an exclusive `flock` for the daemon's whole life
(`std::fs::File::try_lock`, stable since Rust 1.89). The lock is the only
source of truth for "this thread has a live owner". The socket file and
`run/<id>.json` are hints: a daemon that gets the lock may delete a stale
socket. The embedded modes take the same lock, so a thread never has two
writers.

### 1.4 Lifetime

| State | Policy |
| --- | --- |
| No user message yet, last client leaves | Exit at once. Nothing was written to `threads/`. |
| Idle, at least one client attached | Stay. |
| Idle, no client | Exit after `daemon.linger` (default 10 minutes). The thread stays resumable from disk. |
| Idle, no client, its model has no key | Exit after 2 seconds: the user sets a key and comes back, and only a new process sees it. |
| Idle, a background task runs, no client | Stay (saved threads only; see [background-tasks.md](background-tasks.md)). |
| Turn running, no client | Keep running to the end of the turn, then start the linger timer. |
| Approval pending, no client | Wait up to 24 hours, then deny and end the turn. `capy threads` shows "needs approval". |
| `--exit-when-done` (used by `capy -p`) | Exit when the turn ends. |
| `SIGTERM` (logout, shutdown) | Abort the turn, record it as interrupted, fsync, stop MCP servers, exit. |

Before exiting, a daemon closes stdio MCP servers the way the MCP branch does
(close stdin, grace period, then signals) and removes its `run/` files.

### 1.5 Layout under `~/.capy`

`CAPY_HOME` overrides the root (tests use it). Directories are `0700`, files
`0600`.

```
~/.capy/
  config.toml                 existing; gains [daemon], [update], [threads]
  history.jsonl               existing input history (client side)
  skills/                     existing
  current -> versions/0.4.0   symlink, flipped atomically by the updater
  versions/
    0.3.2/capy                a running old daemon keeps using its own file
    0.4.0/capy
  update.json                 update check cache and state (section 7)
  update.lock                 one updater at a time
  threads/
    <thread-id>/
      journal.jsonl           append-only record of the thread (section 3)
      meta.json               small summary for listings, rewritten at turn end
      blobs/<sha256>          images, kept out of the journal
      tasks/<n>.log           output of background tasks
  run/
    <thread-id>.lock          held by the live daemon
    <thread-id>.sock          its socket
    <thread-id>.json          pid, version, protocol range, state; for listings
    ui-<pid>.json             UI state handed to a restarting client (section 6)
  logs/
    daemon.log                all daemons append here; rotated at 5 MiB
```

`~/.local/bin/capy` is a symlink to `~/.capy/current/capy`.

If `run/<id>.sock` would exceed the socket path limit (104 bytes on macOS, 108
on Linux), sockets go to `$XDG_RUNTIME_DIR/capy/` or `/tmp/capy-<uid>/`
instead (created `0700`; refused unless it is a real directory owned by the
user with mode `0700`). `run/<id>.json` records the real path.

### 1.6 Logging

`tracing` with a plain line format, appended to `logs/daemon.log`:
timestamp, level, short thread id, pid, message. Each line is one `write` on
an `O_APPEND` file, the same trick `history.jsonl` uses, so daemons do not
interleave. A panic hook logs the panic and the daemon exits. The log holds
event kinds, sizes, durations and error text. It never holds request bodies,
headers, tool output or environment values. `CAPY_LOG=debug` raises the level.

### 1.7 Crash recovery

The daemon dies mid-turn (panic, `kill -9`, out of memory, reboot):

1. The client sees end of file without a `closing` event. It retries the
   socket for 2 seconds, then probes the lock.
2. Lock free: the daemon is gone. The client writes
   `⚠ capy's background process for this thread stopped unexpectedly. Restarting it… (see ~/.capy/logs/daemon.log)`
   into the message area and spawns a new daemon for the same thread.
3. The new daemon loads the journal and repairs it (section 3.5): tool calls
   without a result get an "interrupted" result, the turn is closed as
   `interrupted`.
4. The client shows `⚠ The turn was interrupted. Send a message (for example "continue") to pick it up.`

What survives: everything up to the last completed step (user message, each
full model reply, each tool result). What is lost: the reply that was
streaming, a tool call that was running, and its child processes.
Capy does not re-send the request on its own: it costs money and a
half-finished tool call may have had side effects. The user decides.

### 1.8 When the daemon cannot start

1. Spawn failed, or no connection within 5 seconds, and the lock is free:
   the client runs the engine embedded and shows a toast:
   `Running without a background process (<reason>). This thread stops when you quit.`
   The thread is still journaled and resumable later.
2. The lock is held but the socket does not answer: no fallback (there must
   be one writer). The client reports the pid from `run/<id>.json` and
   suggests `capy threads stop <id> --force`.
3. `CAPY_NO_DAEMON=1` or `[daemon] enabled = false` selects embedded mode on
   purpose. This is today's behaviour plus persistence.

Embedded mode loses detach, G2 for a running turn (a client restart stops the
turn; `/update` says so and waits for the turn to end) and daemon upgrade. It
exists because sockets and background processes are not available everywhere
(sandboxes, some CI), and because it is nearly free: it is the same engine
behind a different transport, and the tests need that transport anyway.

**Windows:** out of scope. Capy on Windows would run embedded only. Named
pipes and an exit-and-respawn upgrade can come later.

## 2. Ownership split

### 2.1 Modules

| Module (today) | Side | Change |
| --- | --- | --- |
| `agent.rs` | daemon | Event sink becomes a tokio channel into the session. Approval policy hook (section 8.1). |
| `llm/*` (adapters, `REGISTRY`, usage, keys) | daemon | None in the adapters. `Registry::save_choice` is called by the daemon. |
| `tools/*` run, check, risk | daemon | None. The daemon's cwd is the workspace root, so `"."` stays right. |
| `tools::describe`, `summarize`, `detail`, `preview` | daemon | Called by the daemon to fill display fields of events. The client stops calling them. |
| `prompt.rs` (session snapshot) | daemon | `SessionPrompt` derives serde so it can be journaled. |
| `skills.rs` | daemon | Discovery, the prompt section and `/skill` expansion run in the daemon. The client gets names and descriptions for the popup. |
| `mcp/*` (MCP branch) | daemon | Notices become `notice` events. Spawning changes in phase 5b. |
| web tools | daemon | None. |
| `attachment.rs` | client | Encodes images. They travel in `turn.send`. |
| `ui/*` | client | `App` drops `history`, `prompt`, `skills`, `registry`, `usage` and the agent task. It holds a `Client`. |
| `ui/turn.rs` | client | Consumes protocol events instead of `AgentEvent`. |
| `ui/history.rs` (input history) | client | None. It is a per-terminal convenience. |
| `ui/palette/picker.rs`, `usage_meter.rs` | client | Rows come from `models.list` and the thread snapshot. |
| `/config`, `/skills`, `/mcp` | client asks daemon | `info.get` returns the markdown. The daemon's view is the one in effect. |
| `headless.rs` (print-mode branch) | client | Drives a `Client` on an embedded or background daemon. |
| `cli.rs`, `main.rs` | both | Dispatch to TUI, `-p`, `daemon`, `threads`, `update`. |

New modules:

```
src/paths.rs          ~/.capy layout, CAPY_HOME
src/thread/           ThreadId, journal (records, writer, reader, repair), store (list, meta, blobs)
src/session.rs        the engine: one thread's state and turn loop, transport-agnostic
src/proto.rs          wire types and framing, shared by daemon and clients
src/daemon/           process lifecycle: lock, listen, connections, idle policy, spawn, upgrade, procs
src/client.rs         connect (socket or in-memory), requests, event channel, reconnect
src/update/           check, manifest, verify, install, rollback
```

### 2.2 The session (engine)

`Session` is a tokio task that owns what `ui::App` owns today for the
conversation: `history: Vec<Message>`, the frozen `SessionPrompt` and skill
catalog, the model and per-model efforts, usage totals, the running turn and
a pending approval. It has an inbox of commands and broadcasts events. It
knows nothing about sockets.

```
            commands (mpsc)                    events (broadcast)
 conn task ───────────────►┌───────────┐──────────────────────► conn task ─► client
 conn task ───────────────►│  Session  │──────────────────────► conn task ─► client
                           │           │
                           │  journal ◄┤ every durable event is appended first
                           └─────┬─────┘
                     AgentEvent  │ spawn / abort
                           ┌─────▼─────┐
                           │ run_turn  │  (agent.rs, unchanged loop)
                           └───────────┘
```

The session does what `App::receive_events`, `App::send` and `App::cancel` do
today: push replies and tool results into the history, check vision before
sending, expand a `/skill` invocation, add "Cancelled by the user" results
for unfinished calls on cancel. That logic moves, it is not rewritten.

### 2.3 Thread model

| Field | Notes |
| --- | --- |
| `id` | UUIDv7 (time-sortable). Shown as its first 12 hex digits (see 10, phase 1b as built). CLI accepts a unique prefix. |
| `workspace_root` | The launch directory, canonical. Fixed for the thread. |
| `project_dir` | Git top-level or the workspace root. Groups threads for listings, as input history does. |
| `title` | First line of the first user message, cut to 80 characters. |
| `model`, `effort` | Thread settings. Stored as names, resolved in the daemon's registry. |
| `prompt` | The session snapshot and skill list, captured once and persisted so a restarted daemon renders the same system prompt (prompt cache). |
| `history` | Rebuilt from the journal. |
| `usage` | Per-model token totals and billed web requests. |
| `state` | `idle`, `running`, `approval`, plus `interrupted` as a flag on the last turn. |

- **Multiple threads:** one daemon each. The TUI shows one thread. `/new`
  starts another, `/resume` switches (disconnect, connect elsewhere).
- **Multiple clients on one thread:** all receive the same events. Any client
  may send a message (refused with `busy` while a turn runs, as today), cancel,
  answer an approval (first answer wins, the others see it resolved) or switch
  model. A user message is rendered when the daemon's `user_message` event
  arrives, by every client including the sender, so all show the same order.
- **Detach:** close the connection. Quitting the TUI while a turn runs
  detaches and prints how to go back (section 10, "Quitting").
  Esc still cancels the turn.
- **Listing:** `capy threads` and `/resume` read `threads/*/meta.json`,
  filter by project, and mark live ones from `run/`. No daemon is contacted.

CLI surface:

```
capy                       new thread in the current directory
capy -c, --continue        most recent thread of this project (attach if live, else resume)
capy -r, --resume [ID]     pick a thread, or name one
capy attach ID             the same by id, from any directory
capy threads [--all] [--json] | stop ID [--force] | rm ID | prune
capy -p … [--detach] [--resume ID | -c]
capy update [--check | --rollback | --status]
capy daemon …              hidden
```

## 3. Persistence

### 3.1 Format

An append-only journal per thread, JSON Lines, one record per line, UTF-8.
A journal rather than snapshots because:

- Appending one line is the whole write path. No read-modify-write, and a
  crash can only damage the last line.
- The journal is the replay source for attaching clients. Live events and
  replayed events go through the same projection, so they cannot drift.
- It matches what the repo already does for `history.jsonl`.

`meta.json` is a cache for listings. It can always be rebuilt from the journal.

### 3.2 Records

Every record has `seq` (0, 1, 2, … per thread), `ts` (Unix milliseconds) and
`type`. Readers ignore unknown types and unknown fields.

| `type` | Fields | Written when |
| --- | --- | --- |
| `thread_started` | `format: 1`, `id`, `capy_version`, `workspace_root`, `project_dir`, `prompt` (the `SessionPrompt`), `skills` (name, description, source, path, dir) | First user message, or command that the user ran with `!`. Always `seq` 0. |
| `turn_started` | `turn`, `model`, `effort` | A user message is accepted. |
| `user_message` | `turn`, `client_msg_id`, `shown` (what the screen shows), `content` (what the model gets: text parts and `{image: {mime, blob, width, height}}`) | With `turn_started`, before the first request. |
| `assistant_message` | `turn`, `request`, `message` (the full `AssistantMessage`: text, thinking with signature, tool calls, opaque blocks, stop reason) | A model request completes. |
| `usage` | `turn`, `model`, `usage`, `web_requests` | A model request ends, including by error or cancel. Billed web calls are added here. |
| `tool_result` | `turn`, `call_id`, `content`, `is_error`, `images` (blob refs, MCP), `synthetic` (optional reason) | A tool finishes, is skipped, denied, cancelled or interrupted. |
| `approval` | `turn`, `call_id`, `reason`, `allowed`, `by` (`client` or `policy`) | An approval is answered. |
| `turn_ended` | `turn`, `outcome` (`completed`, `failed`, `cancelled`, `interrupted`), `error` | The turn is over. |
| `model_changed` | `model`, `effort` | The thread's model or effort changes. |

[background-tasks.md](background-tasks.md) adds `message_waiting`,
`message_taken`, `task_started` and `task_ended`. [compaction.md](compaction.md)
adds `compaction`. [subagents.md](subagents.md) adds `agent_started` and
`agent_ended`, and the field `agent` of `usage`. [production.md](production.md),
section 10, adds `user_command`.

Thinking and signatures are stored because the next request must send them
back unchanged. Streaming deltas are not stored.

### 3.3 Writes and fsync

- The session appends a record before it broadcasts the matching event
  (write-ahead). A client never sees a durable event that is not in the file.
- Each record is one `write_all` on a file opened with `O_APPEND`.
- `sync_data` at `turn_ended`, before a handover `exec`, and on clean exit.
  Not after every record: a process crash does not lose page-cache data, so
  only power loss or a kernel panic can lose the tail of a running turn, and
  that turn is lost anyway.
- `meta.json` is written to a temporary file and renamed, at turn end and on
  model change.
- The `threads/<id>/` directory is created at the first user message. A
  thread nobody typed into leaves nothing behind.

### 3.4 Versioning, size, privacy

- **Format version** is in `thread_started.format`. Additive changes (new
  record types, new optional fields) keep `format: 1`, which is why readers
  must ignore what they do not know. A breaking change bumps it. The new
  binary migrates on open by writing `journal.jsonl.new` and renaming, keeping
  the old file as `journal.v1.bak`. A binary that meets a higher format than
  it knows refuses the thread with "written by a newer capy". Consequence: a
  format bump breaks rollback for threads touched by the new version. Bumps
  should be rare, and the release notes must say so.
- **Size:** tool results are already capped by the tools (30,000 to 48,000
  characters). Images go to `blobs/` by content hash. A line is at most
  8 MiB. Listings read only `meta.json`.
- **Retention:** `[threads] keep_days = 90`. A daemon prunes older threads
  without a live lock when it starts. `capy threads rm` and `prune` do it by
  hand.
- **Privacy:** the journal holds the conversation in plain text, including
  tool output (a `cat .env` the model ran is in there). That is the same
  exposure as other coding agents' transcripts, and it is why the directory
  is `0700`. Never written: API keys, environment values, HTTP headers, MCP
  `env` and header values. Guidance file contents (`AGENTS.md`) are written,
  as part of the prompt snapshot.

### 3.5 Interrupted turns

On open, the owner (holding the lock) repairs the journal:

1. Read line by line. At the first line that does not parse, truncate the
   file there and log it.
2. Rebuild the history.
3. If the last turn has no `turn_ended`: for every tool call of that turn
   without a result, append a `tool_result` with `is_error: true`,
   `synthetic: "interrupted"` and the text
   `Interrupted: capy stopped while this call was running. It may have partly run; check before repeating it.`
   Then append `turn_ended` with `outcome: "interrupted"`.

The history is then valid for the next request (every tool call has a
result). The request is not re-issued. The same repair covers a reboot, a
crash and `SIGKILL`.

### 3.6 As built (phase 1b storage library)

`src/paths.rs` and `src/thread/{mod,journal,store}.rs` implement 1.3, 1.5
and 3.1 to 3.5. Where they settle details the text above left open, or differ
from it:

- **Record types are the journal's own**, not the `llm` types with serde
  added, so the in-memory types can change without changing the file. The
  `llm` types are unchanged. `prompt.rs` and `skills.rs` derive serde for the
  snapshot (`SessionPrompt.os` and `arch` became `String`).
- **Content parts are internally tagged**, so readers can skip unknown parts:
  `{"type":"text","text":…}`, `{"type":"image","mime","blob","width","height"}`
  (width and height when the image header gives them). Assistant messages are
  `{"content":[{"type":"text"|"thinking"|"tool_call"|"opaque",…}],"stop":"end_turn"|…}`.
  Unknown record types, fields, parts and enum values are read and skipped.
- **Numbering:** turns count from 1, `request` from 0 within a turn.
  `thread_started` is boxed in memory, which does not change the format.
- **Repair cuts less than "the first line that does not parse".** Only a line
  that is not JSON, has no newline, or is over 8 MiB is treated as a torn
  write and cut off, together with everything after it. If the cut-off bytes
  held at least one complete line, they are first saved to
  `journal.jsonl.discarded-<ms>` (0600). A complete JSON line that is a
  known record with bad fields is not cut: the open fails with "damaged" and
  the file is left alone. Truncating there could throw away a valid tail.
- **History rebuild is defensive.** A tool call without a result in an
  already-ended turn (only a bug can leave one) gets an in-memory
  "interrupted" result, and a result without a call is left out. Every
  rebuilt history is a valid request.
- **Writes:** a write that fails partway is cut back to the previous length,
  so a fragment never glues itself to the next record. `meta.json` is also
  written at the first user message, so a thread whose first turn crashed is
  listed. A failed `meta.json` write never fails an append. Listings rebuild a
  missing or damaged `meta.json` from the journal in memory, and only the
  owner writes it.
- **Lock files:** `run/<id>.lock` is removed when the lock is released, while
  it is still held. After locking, a taker checks that the path still names
  the file it locked (device and inode) and retries if not, which makes the
  removal race-free. Listings probe with a shared `try_lock` and create
  nothing. `lock` retries for about 50 ms before it reports `Locked`, so a
  probe cannot make a starting daemon give up.
- **Permissions:** `threads/`, `run/`, thread directories and `blobs/` are
  created `0700` (a wider existing mode is tightened). Journal, meta, blobs
  and lock files are `0600`. An existing `~/.capy` is not tightened, since
  older capy created it `0755` and it holds only config and input history
  directly. It is refused if it belongs to another user or is group- or
  world-writable. The socket fallback directory must be a real directory of
  the user with mode exactly `0700`.
- **Retention:** `prune(keep_days, now)` uses `meta.updated_ms` (else file
  times) and deletes under the thread's lock, so live threads are skipped.
  `keep_days = 0` keeps everything. Directories in `threads/` that are not
  thread ids are never touched.
- **`persist = false`** is `ThreadStore::with_persist(false)`. New threads
  write nothing (no journal, meta or blobs; records still get their `seq`).
  Locks still work. Threads already on disk open as usual.
- **Not done in this slice:** parsing `[threads] keep_days` and `persist` in
  `llm/config.rs` (done in phase 1c, see 10).
- **`CAPY_HOME` everywhere (done after phase 4):** `config.toml`,
  `history.jsonl` and `skills/` also resolve through `paths::Home`.

## 4. Protocol

### 4.1 Transport and framing

- Unix domain stream socket, path in section 1.5, mode `0600`. No TCP.
  Windows named pipes are out of scope.
- JSON Lines: one JSON object per line, UTF-8, `\n` terminated. Maximum line
  32 MiB inbound (a message with images), 8 MiB outbound. Longer lines close
  the connection.
- Why JSON and not a binary format: it can be inspected with `nc -U`, it
  tolerates unknown fields (which the compatibility rules rely on), the
  journal and the wire share serde types, and local throughput is not a
  concern.
- No new crate: `tokio::net::UnixStream`, a `BufReader` and a length-guarded
  `read_until`.

### 4.2 Handshake

The first line in each direction is the handshake. **Its shape is frozen:**
any future version must be able to read these three objects, so two versions
with no common protocol can still tell each other so.

```json
→ {"capy":"hello","protocol":{"min":1,"max":1},
   "client":{"kind":"tui","version":"0.4.0","exe":"/Users/me/.capy/versions/0.4.0/capy"},
   "capabilities":["approvals"],"resume_after":null}
   (and "token", where commands could reach the socket: see sandbox.md, section 9)

← {"capy":"welcome","protocol":1,
   "daemon":{"version":"0.4.0","pid":4242},
   "capabilities":["images","skills","mcp","upgrade.exec"],
   "thread":{ …snapshot, section 4.5… }}

← {"capy":"incompatible","protocol":{"min":2,"max":3},
   "daemon":{"version":"0.6.0","pid":4242},
   "busy":true,"will_upgrade":false,
   "message":"This thread is hosted by capy 0.6.0. Restart capy to update."}
```

- The daemon picks the highest version in both ranges.
- `client.kind` is `tui`, `print` or `cli`. `client.exe` and `client.version`
  feed the upgrade rule (section 5.4).
- `capabilities` are feature flags for additive features. A client without
  `approvals` (the `-p` client) is never counted as someone who can answer.

### 4.3 Compatibility rules

1. Additive changes do not bump the protocol version: new events, new
   requests, new optional fields. Both sides ignore unknown fields and unknown
   event types. A request the daemon does not know gets `unknown_method`.
   Additive features that need the other side's cooperation are announced as
   capabilities.
2. A breaking change bumps the version. **Every release supports the previous
   protocol version as well as its own** (`min = max - 1`).
3. New client, old daemon (the common case: the client was updated while a
   turn runs): they speak the daemon's version. The client hides features the
   daemon lacks. The daemon learns from `hello` that a newer capy exists and
   upgrades at its next idle point.
4. Old client, new daemon (two terminals on one thread, one restarted): they
   speak the client's version if it is still supported. Otherwise the client
   gets `incompatible` and shows "restart capy to update".
5. New client, daemon too old for it: `incompatible` with `will_upgrade: true`.
   The client shows
   `This thread is still running on capy 0.2.0. It switches when its turn ends.`
   and retries every 2 seconds. The user can stop the thread instead.

### 4.4 Messages

After the handshake:

```
client → daemon   {"id":7,"method":"turn.send","params":{…}}
daemon → client   {"id":7,"result":{…}}   or   {"id":7,"error":{"code":"busy","message":"…"}}
daemon → client   {"event":"text_delta","data":{…}}                 ephemeral
daemon → client   {"event":"tool_result","seq":41,"data":{…}}       durable (has seq)
```

**Requests**

| Method | Params | Result / errors |
| --- | --- | --- |
| `turn.send` | `client_msg_id`, `text`, `images: [{mime, data, width, height}]` | `{turn}`. Errors: `busy`, `no_vision`, `skill_failed`, `upgrading`. Deduplicated by `client_msg_id`, so a client may re-send after a reconnect. |
| `turn.cancel` | | `{}`. No-op when idle. |
| `approval.answer` | `approval_id`, `allow` | `{}`. Error `stale` if already answered or the turn ended. |
| `thread.set_model` | `model`, `effort`, `save` | `{model, effort, key}` with `key` = `found`, `ant_login` or `missing`. Errors: `busy`, `unknown_model`, `bad_effort`. `save: true` also writes `config.toml` (the TUI sets it, `-p` does not). |
| `models.list` | | Rows for the model page: provider, id, effort, efforts, vision, key status. Never a key. |
| `info.get` | `topic`: `config`, `skills`, `mcp` | `{markdown}` |
| `daemon.status` | | Version, pid, uptime, state, attached clients, pending upgrade, MCP server states. |
| `daemon.upgrade` | `exe`, `allow_downgrade` | `{scheduled: true}`. Applies at the next idle point. |
| `daemon.shutdown` | `force` | Exits when idle. With `force`, aborts the turn first (recorded as cancelled). |
| `ping` | | `{}` |

The methods and events for messages during a turn and for background tasks are
in [background-tasks.md](background-tasks.md), section 5. Those for compaction
are in [compaction.md](compaction.md), section 10, and those for sub-agents in
[subagents.md](subagents.md), section 9. `thread.command` is in
[production.md](production.md), section 10.

Approvals are **not** a request from the daemon that a connection must
answer. An approval is state in the session, announced by an event and
answered by a client request. That way it survives the asking client going
away, a second client can answer it, and a client that attaches later finds
it in the snapshot.

**Events.** Today's `AgentEvent` and `StreamEvent` map as follows.

| Event | Durable | Data | Replaces |
| --- | --- | --- | --- |
| `user_message` | yes | `turn`, `shown`, `client_msg_id` | local echo in `App::send` |
| `turn_started` | yes | `turn`, `model`, `effort` | |
| `request_started` | no | `turn`, `request` | `AgentEvent::RequestStart` |
| `retry` | no | `retry`: `reason`, `wait_ms`, `attempt`, `of`; or null when a reply comes in ([retries.md](retries.md)) | `AgentEvent::Retry` |
| `thinking_started` | no | | the first `StreamEvent::ThinkingDelta` of a request |
| `text_delta` | no | `text` | `StreamEvent::TextDelta` |
| `tool_call_started` | no | `name` | `StreamEvent::ToolCallStart` |
| `reply` | yes | `text`, `stop`, `tool_calls: [{id, name, arguments, title}]` | `AgentEvent::Reply` |
| `approval_requested` | no (state) | `approval_id`, `call_id`, `title`, `reason`, `preview` | `AgentEvent::Approve` |
| `approval_resolved` | yes | `approval_id`, `call_id`, `allowed`, `by` | the oneshot answer |
| `tool_result` | yes | `call_id`, `is_error`, `summary`, `detail` | `AgentEvent::ToolResult` |
| `usage` | yes | `model`, `usage`, `web_requests`, `price` | `StreamEvent::Usage`, `AgentEvent::WebRequest` |
| `turn_ended` | yes | `turn`, `outcome`, `error` | `AgentEvent::Error`, `AgentEvent::Done` |
| `model_changed` | yes | `model`, `effort` | |
| `notice` | no | `level` (`info`, `warn`, `error`), `show` (`toast`, `message`), `text` | toasts, config and skill warnings, MCP notices |
| `synced` | no | `turn` (in-progress state, or null) | |
| `closing` | no | `reason` (`upgrade`, `idle`, `shutdown`, `lagged`), `reconnect` | |

Notes:

- `reply` carries what a client displays. Thinking text, signatures and opaque
  blocks stay in the daemon. Thinking deltas are not sent, only
  `thinking_started` once per request: the UI shows what the request is doing
  (waiting, thinking, writing) and a timer, which runs from `request_started`.
  A `thinking_text` capability can add them later.
- `title`, `summary`, `detail` and `preview` are computed by the daemon with
  `tools::describe` and friends. The client treats them as text. A client
  therefore renders tools it has never heard of (a newer daemon, MCP tools),
  and paths are shown relative to the thread's workspace, not the client's cwd.
- `usage` is a delta. Totals are in the snapshot.

### 4.5 Attach, replay, resume

The thread snapshot in `welcome`:

```json
{"id":"0193a5b2-…","workspace_root":"/work/app","project_dir":"/work/app",
 "title":"fix the failing test","state":"running","last_seq":57,
 "model":{"provider":"anthropic","id":"claude-opus-5-5","effort":"high",
          "efforts":["low","medium","high","xhigh","max"],"vision":true},
 "usage":[{"model":"anthropic/claude-opus-5-5","name":"claude-opus-5-5",
           "usage":{…},"price":{…}}],"web_requests":2,
 "skills":[{"name":"pdf-processing","description":"…"}],
 "warnings":["⚠ ~/.capy/config.toml: …"]}
```

After `welcome` the daemon sends:

1. Every durable event with `seq > resume_after` (all of them when
   `resume_after` is null), projected from the journal by the same function
   that projects live records.
2. `synced`, with the in-progress turn if there is one: `turn`, `request`,
   milliseconds since the request started, `partial_text` (the reply text
   streamed so far), `started_tools` (names), `thinking` (whether the model has
   thought in it), and `pending_approval`.
3. Live events.

The client draws once after `synced`. A fresh client builds its message list
by feeding replayed events through the same code that handles live ones, so a
reattached screen equals the original. A reconnecting client keeps its
message list (and scroll position, expanded rows), sends its last `seq`,
drops the partial text of the request it was showing, and takes `synced`
instead.

### 4.6 Backpressure and slow clients

- The agent never waits for a client. The session publishes to a
  `tokio::sync::broadcast` channel (capacity 4,096).
- Each connection has a writer task. If it falls behind (`Lagged`) or a write
  blocks for 5 seconds, the daemon sends `closing {reason: "lagged"}` if it
  can and drops the connection. The client reconnects with `resume_after`.
  Nothing durable is lost because replay comes from the journal.
- Requests on one connection are handled in order. Each connection has its
  own reader task, so one stuck client cannot delay another.
- The client side: a tokio task reads the socket and forwards events over a
  `std::sync::mpsc` channel. The UI loop keeps its current shape (poll input,
  `try_recv`), so the draw loop is not rewritten.

## 5. Non-interrupting daemon upgrade

### 5.1 Hard limits

- A model reply in flight is an HTTP/TLS stream held in process memory. It
  cannot cross an `exec` or move to another process.
- Child processes survive `execve` of their parent (same pid). File
  descriptors survive when `FD_CLOEXEC` is cleared. Rust and tokio set it by
  default.
- A process cannot adopt another process's children. It can receive their
  pipes (`SCM_RIGHTS`) but cannot `waitpid` them.

So any design has exactly one way to keep a streaming reply alive: leave the
process that owns it alone until the turn ends. The designs differ in what
they do with everything else meanwhile.

### 5.2 Options

| | A. Shared daemon, exec at global idle | B. Shared daemon, blue/green | C. Stable process holder | **D. Daemon per thread, exec at thread idle** |
| --- | --- | --- | --- | --- |
| How | One daemon for all threads. When no thread is mid-turn, it `exec`s the new version. (Amp's runner drains like this.) | New daemon takes the socket for new work. Old one keeps mid-turn threads, hands each over when idle, exits when empty. | A small process that never updates holds bash children and MCP servers. The daemon above it restarts freely. | Each thread's daemon `exec`s the new version when its own turn ends. |
| Streaming reply | Safe (waits). | Safe (stays in blue). | **Lost** on daemon restart unless combined with A or B. | Safe (waits). |
| Running bash | Safe. | Safe. | Safe. | Safe. |
| MCP servers | Safe (children of the same pid). | Each must move between processes: fd passing, orphaned children, no `waitpid`, shared servers stuck until all their threads idle. | Safe. | Safe (children of the same pid). |
| When does it happen | Only when *every* thread is idle. With background tasks that can be never. Forcing it means refusing new turns for as long as the slowest one runs. | Per thread, promptly. | Any time. | Per thread, promptly. |
| State transfer | Whole daemon across exec. | Per thread through disk, plus fds through the socket. | A second protocol, and the holder "never updates" only until it has a bug. | One thread across exec. |
| Routing during the switch | None. | Clients must find which daemon has which thread. Needs per-thread locks and a registry on disk anyway. | None. | None. Each thread has its own socket. |
| Fits today's code | No. Needs per-thread cwd, environment, registry, MCP set. | No. Same, plus handover. | No. Same, plus the holder. | Yes. One session per process, as now. |

### 5.3 Decision: D

- B is the only alternative that upgrades promptly, and it already needs
  per-thread locks, a per-thread on-disk state and a way to find a thread's
  owner. D is that infrastructure without the shared daemon on top.
- D never moves anything between processes. The pid stays, so children stay
  children, the lock stays held and the socket stays bound.
- The cost of D is one process per live thread (a tokio runtime and an HTTP
  client, roughly 10 to 20 MB each) and no sharing between threads. Idle
  daemons without clients exit after the linger time.
- What a shared daemon would add later (a queue with a concurrency limit, MCP
  servers shared per workspace) can be built as a separate coordinator if it
  is ever needed. The protocol does not depend on the choice.

### 5.4 When a daemon upgrades

**Rule: a daemon follows its newest client. Without clients, it follows
`~/.capy/current`.**

- `target` = the highest version among the executables of attached clients
  (`hello.client.exe`, version from `hello.client.version`) and
  `~/.capy/current/capy` (version from the directory name the symlink points
  to). If `target` is newer than the daemon, an upgrade is pending. The
  preflight confirms the version before anything is replaced.
- `[daemon] follow_updates = false` turns the rule off. Daemons then switch
  only when told (`daemon.upgrade`).
- It is applied at the next **idle point**: no turn running, no approval
  pending, no background task, the command inbox empty, no MCP server still connecting (bounded
  wait of 30 seconds; after that such a server is simply restarted by the new
  version).
- The daemon re-checks `current` at each turn end and every 5 minutes while
  idle (a `readlink`, no file watcher).
- Following the client keeps the daemon from getting ahead of the client the
  user is looking at. The user restarts the TUI into the new version (one
  click, section 6), the new client says hello, the daemon follows when it is
  idle. This also works for installs capy does not manage (Homebrew, `cargo
  install`): the target is simply the client's executable.
- Downgrades happen only on request: `capy update --rollback` sends
  `daemon.upgrade {exe, allow_downgrade: true}` to every live daemon.

### 5.5 The handover

```
old image (v1)                                              new image (v2)
──────────────                                              ──────────────
idle point reached, upgrade pending
 1 refuse new turns: turn.send → error "upgrading"
 2 journal.sync_data(); write meta.json
 3 preflight: run `<v2> daemon --preflight` (3 s limit)
     prints {"version","protocol","handover":[1],"journal":[1]}
     not ok → cancel the upgrade, keep serving, notice + log
 4 broadcast closing{reason:"upgrade",reconnect:true}
   flush and close client connections (200 ms limit)
 5 stop the MCP client tasks; keep our own copies of each
   server's stdin/stdout/stderr pipe fds open
 6 write handover state to an unlinked 0600 temp file
 7 clear FD_CLOEXEC on: listener, lock, handover file, MCP pipes
 8 exec <v2> daemon --thread <id> --adopt
        --listener-fd L --lock-fd K --handover-fd H
     exec failed → set FD_CLOEXEC back, re-adopt the MCP
     pipes ourselves (same code as the new image), keep serving
                                                            a set FD_CLOEXEC on inherited fds
                                                            b load config; open and repair the journal
                                                            c read handover; adopt MCP servers (5.7)
                                                            d write run/<id>.json with the new version
                                                            e accept on the inherited listener
clients: connection closed → reconnect (queued in the
listen backlog during the exec, never refused) → hello with resume_after
```

The contract between versions is small on purpose:

- The command line flags above.
- The handover file: JSON with `format: 1`, parsed tolerantly.

```json
{"format":1,"thread":"0193a5b2-…","from_version":"0.3.2",
 "efforts":{"anthropic/claude-opus-5-5":"xhigh"},
 "linger_deadline_ms":null,
 "mcp":[{"name":"github","transport":"stdio","config_hash":"…",
         "pid":5150,"pgid":5150,"stdin_fd":9,"stdout_fd":10,"stderr_fd":11,
         "peer_info":{…InitializeResult…},"tools":[…as listed…]},
        {"name":"docs","transport":"http","config_hash":"…","tools":[…]}]}
```

Everything else is rebuilt: the history from the journal, the registry from
`config.toml`, API keys from the environment (which `exec` preserves). The
handover file holds no secrets: no environment, no headers.

If the new image cannot read the handover file, it still has the listener and
the lock from its arguments. It starts cold from the journal, closes every
inherited descriptor it does not recognise (the MCP servers see end of file
and exit) and starts the servers fresh.

### 5.6 What happens to each thing

| Thing | During a client update | During a daemon upgrade |
| --- | --- | --- |
| Streaming model reply | Continues in the daemon. The new client gets the text so far in `synced`, then deltas. | Cannot coincide: the upgrade waits for the turn to end. |
| Running bash command (long build) | Continues. Its result is journaled when it finishes, attached or not. | Cannot coincide: it is part of a turn. The build finishes on the old version, then the daemon switches. |
| Pending approval | Stays pending in the daemon. The new client finds it in `synced` and shows the panel. | Cannot coincide: a pending approval is not an idle point. |
| stdio MCP servers | Unaffected. | Same process, same pipes, adopted by the new image. Fallback: restart (5.7). |
| HTTP MCP servers | Unaffected. | Reconnected in the background by the new image. The tool list is carried over, so the model's tools do not change. |
| Attached clients | n/a | Get `closing`, reconnect to the same socket within about 100 ms, resume from their last `seq`. |
| A message sent in that window | n/a | The client holds requests without a response and re-sends after reconnecting. `client_msg_id` prevents a double send. |
| The thread lock and socket | Unaffected. | Inherited across `exec`. Never released, never rebound. |

**Precise guarantees**

- **G1.** Between `turn_started` and `turn_ended` the daemon does not `exec`,
  exit or restart on its own account. Only `SIGKILL`, a crash, a reboot,
  `daemon.shutdown --force` or the user's cancel end a turn early.
- **G2.** The client holds no state the thread needs. Killing, restarting or
  replacing a client changes nothing in the daemon except the client count.
- **G3.** The daemon's version changes only at an idle point, by `exec`, after
  a successful preflight of the target binary. If preflight or `exec` fails,
  the old version keeps serving.
- **G4.** A stdio MCP server whose configuration is unchanged keeps its pid
  across the upgrade if adoption succeeds. If it fails, the server is
  restarted before the next turn needs it. Not guaranteed: state inside a
  server that had to be restarted.
- **G5.** See section 3.3.
- **Not guaranteed:** an upper bound on how long a daemon stays on an old
  version (a turn can be long). Survival of a turn across a daemon crash.
  Anything on Windows.

**Failure after `exec`.** If the new version crashes while starting, the
process is gone: MCP servers exit, clients find a free lock and spawn a new
daemon, which starts cold from the journal. The thread was idle and synced, so
no conversation is lost. The preflight exists to make this rare. A version
whose daemon fails to start twice is recorded in `update.json` as bad, and
clients offer `capy update --rollback`.

### 5.7 MCP server adoption (phase 5b)

Today the MCP branch gives the child to rmcp's `TokioChildProcess`, which
owns the pipes and kills the process group on drop. To make servers adoptable:

- The daemon spawns the server itself (`tokio::process::Command`, piped
  stdio, `process_group(0)`, no `kill_on_drop`), takes the three pipe ends
  with `into_owned_fd()`, keeps one duplicate of each for handover, and gives
  rmcp the pair `(stdout, stdin)` as its transport (rmcp accepts any
  `AsyncRead`/`AsyncWrite` pair). A small `daemon/procs.rs` owns pid, pgid and
  fds and does shutdown (close stdin, grace, `SIGTERM`, `SIGKILL` to the group).
- After `exec`, the new image wraps the inherited fds with
  `tokio::net::unix::pipe::{Receiver, Sender}::from_owned_fd` and starts the
  client with `rmcp::service::serve_directly`, which skips `initialize` and
  takes the saved `peer_info`. It then sends `ping` with a 2 second limit.
- Adopted: the server is `Connected` with the saved tool list. Not adopted
  (ping fails, fd invalid, `config_hash` differs): kill the group, start it
  again in the background.
- The new image is not the process that `spawn`ed the child as far as tokio
  knows, so it reaps by pid (`waitpid` with `WNOHANG` on `SIGCHLD`).

Known soft spots, to be proven by the phase 5b spike before committing to it:

- If the old image stops reading in the middle of a line the server is
  writing (an unsolicited notification), the new reader starts mid-message.
  The `ping` check catches a broken stream, and the fallback is a restart.
- rmcp's request ids restart from zero in the new image. No request is in
  flight at an idle point, but a strict server could object to a reused id.

If the spike shows adoption is fragile, phase 5a alone is a sound stopping
point: the daemon upgrades at idle and restarts its MCP servers. G4 then reads
"MCP servers are restarted while the thread is idle".

## 6. Client update

### 6.1 Noticing

- The TUI runs a background check at start and every 6 hours while open,
  gated machine-wide by `update.json` (`last_check`) and `update.lock`, so ten
  open TUIs make one request.
- In `auto` mode it downloads, verifies and installs the new version into
  `versions/<v>/` and flips `current` (section 7.4). Nothing running changes.
- Other TUIs notice by watching the modification time of `update.json` once a
  minute.
- `capy -p` never checks and never downloads. Scripts get the version that
  `current` points to when they start.

### 6.2 What the user sees

1. A toast, once: `capy 0.4.0 is ready. Click “update” or type /update. Your thread keeps running.`
2. A small clickable label next to the model label on the input box border:
   `↑ 0.4.0`. It stays until the client restarts. (No key binding: the text
   area already uses the obvious ones.)
3. One click, or `/update`:
   - the client writes its UI state to `run/ui-<pid>.json`: thread id, input
     draft and cursor, attached images, scroll position, which tool rows are
     expanded, input box height, the usage meter's mode;
   - restores the terminal;
   - `exec`s `~/.capy/current/capy attach <thread> --restore-ui <file>`.
   Same pid, same terminal, no shell prompt in between. If `exec` fails, the
   old client re-enters the TUI and shows the error.
4. The new client attaches, replays the thread, restores the draft and the
   scroll position, and deletes the state file. If a reply is streaming, it
   keeps streaming.
5. The daemon sees a newer client in `hello` and switches at its next idle
   point. The client shows a toast then: `Background process updated to 0.4.0`.

Not restored: output of local commands in the message area (such as
`/model NAME`), since it was never part of the thread, and an open page of the
command palette.

If the user ignores the label, the next `capy` they start is the new version
anyway, because the launcher follows `current`.

In embedded mode (no daemon) step 3 refuses while a turn runs:
`Update after this turn finishes: without a background process, restarting would stop it.`

### 6.3 Installs capy does not manage

When the running executable is not under `~/.capy/versions/` (Homebrew,
`cargo install`, a development build), the client never installs. In `auto`
or `notify` mode it only says
`capy 0.4.0 is available: brew upgrade capy` (or the matching hint).
Development builds do not check at all.

## 7. Update source and distribution

### 7.1 Channel

**GitHub Releases on `musicq/capy-cli`.** The repository is public
(`gh repo view` reports `PUBLIC`), so release assets can be fetched without
credentials. It has no releases yet. No CDN or server to run.

Built with **dist** (the `cargo-dist` crate, 0.34, maintained). It generates
the GitHub Actions workflow, builds the target matrix, makes archives and
checksums and creates the release. Later it can also publish a Homebrew
formula and an npm package.

Targets: `aarch64-apple-darwin`, `x86_64-apple-darwin`,
`x86_64-unknown-linux-musl`, `aarch64-unknown-linux-musl`. Archives are
`.tar.gz` (`unix-archive = ".tar.gz"`), so the updater needs only `flate2`
and `tar`.

### 7.2 Update check

One unauthenticated GET, at most every 6 hours per machine:

```
https://github.com/musicq/capy-cli/releases/latest/download/latest.json
https://github.com/musicq/capy-cli/releases/latest/download/latest.json.minisig
```

This is a redirect to a static asset, not the REST API, so the 60 requests
per hour API limit does not apply. `latest` skips pre-releases and drafts.
A 404 or a network error means "no information": the client tries again at
the next interval and says nothing.

```json
{"schema":1,"version":"0.4.0","published":"2026-12-20T10:00:00Z",
 "notes":"https://github.com/musicq/capy-cli/releases/tag/v0.4.0",
 "protocol":{"min":1,"max":2},
 "assets":{
   "aarch64-apple-darwin":{"url":"https://github.com/musicq/capy-cli/releases/download/v0.4.0/capy-cli-aarch64-apple-darwin.tar.gz",
                           "sha256":"…","size":8123456},
   "x86_64-unknown-linux-musl":{ … }}}
```

`update.json`: `last_check`, `latest` (version seen), `installed`, `previous`,
`highest_seen`, `skip` (versions rolled back from), `bad` (versions whose
daemon failed to start), `last_error`.

### 7.3 Signing and verification

A SHA-256 from the same host proves nothing if the host or the release is
tampered with. So the manifest is signed with **minisign** and the binary
carries the public key.

- The release workflow builds `latest.json` from dist's `dist-manifest.json`
  (artifact names and checksums), signs it with `minisign -S`, and uploads
  both files with the release. Preferred place: one of dist's custom job
  hooks that runs before the release is published, so `latest.json` appears
  together with the archives (to be checked against the dist documentation;
  if it must run after publishing, the 404 rule above covers the gap).
- The secret key is password-protected. Key and password are two secrets of a
  protected GitHub environment that only the release workflow on tags can
  use. An offline copy stays with the owner.
- `src/update/keys.rs` embeds one or two public keys. Two allows rotation:
  ship the next key one release before signing with it.
- Client checks, in order:
  1. Signature of `latest.json` against an embedded key (`minisign-verify`).
  2. `version` is newer than the running one, not below `highest_seen`, not in
     `skip`. (An attacker replaying an old signed manifest gets nothing.)
  3. The asset URL starts with
     `https://github.com/musicq/capy-cli/releases/download/`.
  4. Download with a size limit (`size`), then SHA-256 equals `sha256`.
  5. Unpack, run `<new>/capy --version`, expect the manifest's version. This
     catches a wrong architecture or a damaged file before anything points at it.

Bootstrap trust (the first install) is HTTPS to github.com, as with any
`curl | sh` installer. Every later update is checked against the embedded key.

### 7.4 Install layout

```
download → versions/.tmp-<random>/capy      verify
rename   → versions/0.4.0/                  atomic, never overwrites a file in use
symlink  → current.tmp → versions/0.4.0 ; rename current.tmp → current      atomic flip
```

- A version directory is never modified after the rename. A daemon running
  0.3.2 keeps executing `versions/0.3.2/capy` for as long as it lives. No file
  that is being executed is ever written to (which on macOS would also get
  the process killed for an invalid signature).
- Kept: `current`, `previous`, and every version a live daemon reports in
  `run/*.json`. The rest is removed after a successful install.
- `install.sh` (a release asset, about 40 lines): detect the target, download
  the archive, unpack to a temporary directory, run `./capy update
  --install-self`. That command copies itself to `versions/<v>/`, creates
  `current` and `~/.local/bin/capy`, and prints a PATH hint if needed. The
  layout logic lives in Rust only.

### 7.5 Platforms

- **macOS.** Files fetched by `curl` or by capy itself get no quarantine
  attribute, so Gatekeeper does not block them. Apple Silicon requires at
  least an ad-hoc signature. The linker adds one, but post-processing can
  invalidate it, so the release job ends with `codesign --force --sign -` and
  `codesign --verify`. A Developer ID signature and notarization only matter
  for people who download the archive in a browser. It needs a paid Apple
  developer account, so it is an open question, not part of phase 4.
- **Linux.** Static musl binaries, no glibc version to match. Two
  dependencies build C code (`syntect` with `regex-onig`, the TLS backend), so
  the first release PR must prove the musl builds. Fallbacks: syntect's
  `regex-fancy` feature, or a gnu target built on an old Ubuntu runner.
- **Homebrew and npm.** Later, generated by dist. Both are unmanaged installs
  (section 6.3). The npm package would use per-platform optional
  dependencies, as Amp does.

### 7.6 Settings

```toml
[update]
mode = "auto"              # "auto": download and stage; "notify": only tell; "off"
check_interval_hours = 6
# pin = "0.3.2"            # stay on this version

[daemon]
enabled = true             # false: always run embedded
linger_minutes = 10       # not there yet
follow_updates = true      # false: daemons upgrade only when told (daemon.upgrade)

[threads]
keep_days = 90
```

| Variable | Effect |
| --- | --- |
| `CAPY_NO_UPDATE=1` | No check, no download, no network, not even `capy update`. |
| `CI` | No background check. An explicit `capy update` still runs (as built in phase 4). |
| `CAPY_UPDATE_URL` | Base URL instead of the GitHub one (tests, mirrors). The signature is still required. |
| `CAPY_NO_DAEMON=1` | Embedded mode. |
| `CAPY_HOME` | Root instead of `~/.capy`. |
| `CAPY_LOG` | Daemon log level. |

`llm/config.rs` parses with `deny_unknown_fields`, so the three new tables
must be added to `Config` (the MCP branch does the same for `mcp_servers`).
A capy from before this change warns about them and falls back to defaults.

### 7.7 Rollback

`capy update --rollback`:

1. Flips `current` to `previous`.
2. Adds the abandoned version to `skip`, so `auto` does not put it back. A
   newer release clears it.
3. Tells live daemons on the abandoned version to switch at their idle point
   (`daemon.upgrade` with `allow_downgrade`).

Limits: a journal format bump (section 3.4) keeps the older version from
opening threads the newer one touched. The older client must still speak a
protocol the newer daemons support, which the "previous protocol too" rule
gives for one step.

## 8. `capy -p` and MCP

### 8.1 `capy -p`

`-p` uses the same engine, journal and protocol. It differs in who hosts.

| Invocation | Host | Behaviour |
| --- | --- | --- |
| `capy -p "task"` | Embedded: the `-p` process is the thread's daemon. | Blocks, prints the result, exits. No process is left behind. While it runs, the thread appears in `capy threads` and a TUI can attach and watch. Ctrl+C cancels the turn (exit 130), as on the print-mode branch. |
| `capy -p --detach "task"` | Background daemon with `--exit-when-done`. | Prints the thread id (`{"type":"detached","thread":"…"}` with `--output-format json`) once the daemon has accepted the message, then exits 0. The task continues. |
| `capy -p --resume ID "more"` / `-c` | The live daemon if there is one, else as above. | Continues an existing thread. |
| `capy threads --json`, `capy attach ID` | | How another agent, or the user, follows detached tasks. A later `capy wait ID` can block until the turn ends. |

Embedded is the default because scripts, CI and other agents' sandboxes
should not find stray background processes after a command returns, and
because Ctrl+C should stop the work. Detached is one flag away and is the
building block for "capy runs tasks for other agents".

Print-mode's policies move into the session so that detached runs behave the
same as attached ones. They are set when the thread is created (daemon
arguments, never the prompt, which travels in `turn.send`):

- `--approval ask | deny-continue | allow`. `ask` is the TUI default.
  `deny-continue` is print-mode's rule: a call that would ask is denied with
  the "running non-interactively" message, the run continues, and after 8
  denials the turn fails. `allow` is `--allow-risky`.
- `--max-requests N` is `--max-turns`.

The `stream-json` lines are a projection of protocol events, so the format on
the print-mode branch stays as documented in `HEADLESS.md`.

### 8.2 MCP

- The daemon owns MCP connections: stdio children and HTTP sessions. One set
  per thread, as the MCP branch has one set per process. Its process-wide
  `MCP` instance stays valid.
- Servers start in the background when the daemon starts. `Notice`s become
  `notice` events with `show: "toast"`. `/mcp` is `info.get {topic: "mcp"}`.
- The tool list still only grows within a thread. It is carried across a
  daemon upgrade in the handover state.
- A stdio server gets its environment from the daemon's environment by the
  branch's allowlist rules. The daemon's environment is the creating client's.
- Detaching does not stop servers. They stop when the daemon exits.

## 9. Security

- **Local only.** A Unix socket, never TCP. Remote use is SSH plus `capy
  attach` on that machine.
- **Permissions.** `~/.capy`, `run/`, `threads/` are `0700`. Sockets and
  files are `0600`. The daemon sets `umask(077)` at start. At start it also
  checks that `~/.capy` belongs to the user and is not group- or
  world-writable, and refuses to run otherwise.
- **Peer check.** On every accepted connection the daemon compares
  `UnixStream::peer_cred()` (SO_PEERCRED on Linux, LOCAL_PEERCRED on macOS)
  with its own effective uid and drops anything else.
- **Same user is not a boundary.** Another process of the same user can
  already read the files and signal the daemon. The socket adds nothing to
  that. Consequences accepted: any same-user client can approve a call or ask
  the daemon to upgrade to an executable. The daemon still requires that
  executable to be owned by the user, not world-writable, and to pass preflight.
- **Secrets stay in memory.** API keys live in the daemon's environment and
  memory. They are not in protocol messages (`models.list` returns a status),
  the journal, the log or the handover file. The error redaction in
  `llm/http.rs` and the MCP branch stays in the daemon, before text reaches
  an event.
- **bash children** inherit the daemon's environment, which includes API
  keys. That is today's behaviour and is not changed here.
- **Updates.** Signed manifest, pinned URL prefix, hash check, no downgrade
  without an explicit command (section 7.3).
- **Fallback socket directory** in `/tmp` is checked for owner, mode and
  type before use (section 1.5).

## 10. Implementation plan

Each phase is a PR (or two) that ships on its own and leaves `main` working.

**Before phase 1:** merge `musicq/print-mode` and `musicq/mcp` into `main`.
Phase 1a rewrites how `ui::App` and `headless.rs` drive the agent, and phase
5b changes how MCP servers are spawned. Building on three diverging copies of
`agent.rs` and `ui.rs` would cost more than waiting.

### Test tooling used by every phase

- **Fake LLM.** A third `Provider` that replays a script instead of calling a
  server: `CAPY_TEST_LLM_SCRIPT=/path/script.jsonl` makes a model named
  `test/scripted` available. Each script line is a step: stream these deltas,
  with these pauses, end with this reply (tool calls included). It is compiled
  in always (it is small) so that integration tests can run the real binary.
  *Implemented* (`src/llm/scripted.rs`, format in `docs/testing.md`) as a
  third `Api` variant (`Api::Scripted`, never accepted from `config.toml`)
  dispatched by `provider_for` like the other two. Choices made while
  building it:
  - Setting the variable also makes `test/scripted` the **startup model**
    (the config's `model` and `effort` give way), because the TUI has no flag
    to pick a model and a tmux test should not need a config file. Picking it
    is never saved to `config.toml`.
  - A line can `expect` things about the request (last user text, tool result
    ids and contents, system prompt, offered tools, history length), and can
    end in an `error` (an HTTP-like status or a mid-stream failure).
    `pause_ms` ends at once when the stream is dropped, so cancel tests do
    not wait out the pause.
  - The script position is **per process**. A restarted or upgraded daemon
    (phases 2, 5a) starts again at line 1. Tests that span processes give each
    its own script; a shared position file can be added if a test needs one.
  - Scripts are keyed by model id. In-process tests (phase 1a session tests)
    call `llm::scripted::model(text)` for a model with a fresh id
    (`test/scripted-N`), so parallel tests never share a script and never set
    process environment variables.
- **Hermetic home.** Tests set `CAPY_HOME` to a temporary directory.
- **In-memory transport.** `tokio::io::duplex` between a `Client` and a
  `Session`, no socket, for protocol tests.

### Phase 1a: extract the engine (no behaviour change)

- New `src/session.rs`: `Session` owns history, prompt, skills, model,
  efforts, usage, the running turn and the pending approval. It takes
  `Command`s and emits `Event`s. Both enums already derive serde and already
  have the shape of section 4.4, but travel over in-process channels.
- `agent.rs`: the event sink becomes `tokio::sync::mpsc::UnboundedSender`.
- `ui.rs`, `ui/turn.rs`, `ui/commands.rs`, `ui/model_picker.rs`,
  `ui/usage_meter.rs`: `App` talks to the session only through commands and
  events. `tools::describe`/`summarize`/`detail`/`preview` are called by the
  session to fill event fields.
- `headless.rs`: same, plus the `deny-continue` and `max-requests` policies
  move into the session.
- Tests: the existing agent and UI tests keep passing. New session tests with
  the fake LLM: a turn with tools, cancel mid-stream, deny, the vision check,
  skill expansion, usage totals.
- Crates: none.

**As built** (where the code differs from or adds to the text above):

- `session::Client` is the in-process transport: `request(Command)` (async)
  and `blocking(Command)` (the TUI loop) pair a command with its reply over a
  oneshot, so request ids stay a socket concern. Events go to one consumer
  over a `tokio::sync::mpsc` unbounded channel; the `broadcast` of 4.6 comes
  with phase 2, when there can be several clients. The snapshot is
  `Client::snapshot` (a subset of 4.5: workspace root, project dir, state,
  model, usage, web requests, skills, warnings).
- Events carry no `seq` yet. `Event::is_durable()` marks the durable ones;
  the phase 1b journal assigns `seq` when it writes them.
- Before handling any command the session folds in every agent event already
  queued, so a cancel still counts usage the agent reported before it, and a
  reply to a command reflects everything that happened before it was sent.
  `turn.cancel` aborts the agent task and waits for it before replying, so
  `capy -p` exits only after a running bash child is gone.
- `turn.send` has `expand_skills` (default true). `capy -p` sends false: its
  prompt goes to the model as typed, as before. The session computes `shown`
  (image labels) itself.
- `thread.set_model` returns `{model: {provider, id, effort, efforts,
  vision}, key, save_error}`; `model_changed` carries the same `model`
  object. Saving happens in the session; a save failure is reported, the
  switch stands.
- Results the session adds on cancel ("Cancelled by the user") go into the
  history only, with no `tool_result` event: a client marks unfinished rows
  when `turn_ended {outcome: "cancelled"}` arrives, as the TUI did. Phase 1b
  should journal them as `tool_result` with `synthetic: "cancelled"` and keep
  them out of the event projection, so replay still equals live.
- A policy decision (`deny-continue`, `allow`) is announced with both
  `approval_requested` and `approval_resolved {by: "policy"}`; `capy -p`
  takes the reason from the first. Under `deny-continue` the session rewrites
  the denied call's result to the "running non-interactively" text and starts
  another agent run within the same turn. The error texts keep naming
  `--max-turns` and `--allow-risky`, so `capy -p` output is unchanged.
- MCP stays process-wide. The host (TUI) passes the notice channel to the
  session, which turns notices into `notice` events with the TUI's texts.
  `capy -p` still waits for its servers and prints its own warnings before it
  starts the session. Startup warnings (config, skills, MCP config) travel in
  `Snapshot::warnings`, supplied by the host.
- The session asks `ui::is_builtin_command` which slash names are the TUI's
  own (they win over a skill of the same name). Phase 2 should move that list
  somewhere both sides share.
- The TUI interns effort levels (`&'static str`) received as strings, so the
  label, picker and popup are unchanged.
- Tests use the scripted model (`llm::scripted`). `Config::manual` (test
  builds only) hands each agent run to a test instead of running the agent;
  the TUI and headless tests drive their scripted `AgentEvent`s through it,
  so they go through the real session.

### Phase 1b: thread persistence and resume, in process

- New `src/paths.rs`, `src/thread/{mod,journal,store}.rs`. `prompt.rs` and
  `skills.rs` derive serde for the snapshot. The session journals before it
  emits. `run/<id>.lock` is taken even in process.
- CLI: `capy -c`, `capy -r [ID]`, `capy threads`, `capy threads rm|prune`.
  TUI: `/resume` (a list picker like the model picker), `/new`.
- Replay: a resumed thread's journal is projected to events and fed through
  the normal UI path.
- Tests: record round trips. Journal repair on a torn last line, on a turn
  without an end, on tool calls without results. Replay equals live (run a
  scripted turn, capture the rendered message list, reopen, compare). Two
  processes cannot hold one thread. Retention pruning skips locked threads.
- Crates: `uuid` (v7 ids; already in `Cargo.lock` as a transitive dependency).
- Ships: conversations survive quitting. Useful on its own.

As built (phase 1c wired the 1b storage library into the session):

- **The thread starts at the first message.** The session makes its id up
  front but takes `run/<id>.lock` and creates the directory and journal only
  at the first `turn.send`, so starting and quitting without typing leaves
  nothing. A resumed thread is locked before the session starts and held for
  its lifetime. With `persist = false` no lock is taken for a new thread
  (nothing on disk could be shared) and the journal is a detached in-memory
  one that still numbers records. If creating or appending fails, the session
  switches to a detached journal and says once, in a toast, that the thread
  can't be resumed; the turn goes on.
- **Write ahead, then emit.** Every durable event is a journal record first,
  and the event the UI sees is projected from that record by
  `session/project.rs`, the same code that projects a reopened journal. So
  replay equals live by construction; the tests compare the rendered message
  list of a live turn and of the reopened thread. Events travel in an
  `Envelope { seq, event }`; durable events carry the record's `seq`, others
  `None`. `Snapshot` gained `thread_id` and `last_seq`; the UI treats
  replayed `usage` and `model_changed` (`seq <= last_seq`) as already counted.
- **New event `thread_started { id, saved }`**, projected from record 0. The
  TUI header shows the short id when `saved`.
- **Records:** `approval` gained an optional `approval_id`. Results the session
  adds itself are marked `synthetic`: `cancelled` (Esc or quit; kept in the
  history for the model, never projected, since live they were never shown
  as results), `denied` and `skipped` (projected as usual). Model and effort
  switches, usage and billed web requests are journalled; fsync follows 3.3.
- **Resume** locks, repairs, rebuilds history, restores model and effort
  (an unconfigured model falls back to the startup one with a warning),
  usage, and uses the stored prompt snapshot as is, so the system prompt is
  byte-identical. Skills come from the snapshot too. The journal is projected
  and fed through the normal UI path; an interrupted turn shows
  "interrupted: capy stopped before this turn finished". A thread locked by
  another process is refused with an error that names it.
- **Short ids are 12 hex digits, not 8.** The first 8 hex digits of a UUIDv7
  are the top 32 bits of its millisecond timestamp, which change only every
  ~65 s, so threads started a minute apart shared a short id. 12 digits
  change every 16 ms. An ambiguous prefix lists the full ids.
- **Quitting with a reply running cancels it** (journalled as cancelled) until
  phase 2 can detach it. A new `Inbox::Close` / `Client::close` cancels,
  syncs the journal and drops journal and lock before the TUI exits, which
  then prints how to continue the thread.
- **`/new` and `/resume`** build a new session from the startup prompt and
  skills and the current model; both are refused while a turn runs. MCP
  notices reach whichever session is current through a relay that holds only
  a weak sender. `set_model` resolves names through the projector, so a
  resumed thread's model works even when only the thread knows it.
- **Headless** (`capy -p … -c | --resume ID`) does not replay and picks the
  model itself (the thread's unless `-m`/`--effort`). The `json` result names
  `thread_id` when the thread is saved.
- **Config and CLI:** `[threads] keep_days` (default 90, 0 keeps all) and
  `persist` (default true) in `llm/config.rs`. The TUI prunes at startup;
  a failure is a warning line. `capy threads [--all] [--json]`, `rm ID` and
  `prune` live in `thread/command.rs`.
- **Left for phase 2:** `seq` on the socket (the envelope already has it),
  broadcast to several clients, detach instead of cancel on quit, `attach`,
  `threads stop`.

### Phase 2: protocol and daemon process (opt-in)

- New `src/proto.rs` (handshake, framing, limits), `src/client.rs` (socket
  and duplex transports, request ids, event channel),
  `src/daemon/{mod,conn,spawn}.rs` (lock, listen, peer check, connection
  tasks, replay and `synced`, idle and linger policy, `run/<id>.json`,
  logging, signal handling).
- `main.rs`, `cli.rs`: hidden `capy daemon`.
- The TUI and `-p` go through `Client` always. The transport is in-memory by
  default. `CAPY_DAEMON=1` selects the background daemon.
- Tests: protocol tests over duplex for every request and event. Handshake
  matrix (overlapping ranges, no overlap, unknown fields, unknown events,
  unknown method). Real-binary tests: spawn, attach, a scripted turn, a
  second client sees the same events, kill the client mid-stream and
  reattach, slow client gets dropped and resumes, peer and permission checks,
  stale socket cleanup, two spawners race for one thread, linger exit.
- Crates: `rustix` (setsid, signals, later `fcntl` and `waitpid`; already in
  `Cargo.lock`), `tracing` and `tracing-subscriber` (daemon log).

**As built** (where the code differs from or adds to the text above):

- **One server, two transports.** `daemon/conn.rs` serves a client over any
  byte stream. Without `CAPY_DAEMON` the TUI and `-p` talk to it over
  `tokio::io::duplex`, so the wire format is exercised by every session and UI
  test. `src/client.rs` is the only thing the TUI and `-p` know; the engine's
  own interface is `session::Handle`.
- **Client queues instead of `broadcast`** (4.6). The session keeps one bounded
  queue (4,096 events) per client. Attaching takes the snapshot, the replay,
  the in-progress turn and the new queue in one step inside the session, so
  there is no gap and no double. A client whose queue is full, or that takes no
  byte for 5 seconds, is dropped. It gets `closing {reason: "lagged"}` in the
  first case only; in the second it can't be told.
- **Replay comes from memory.** The session keeps the durable events it
  projected from the journal and sends those, instead of reading the file
  again. It works the same with `persist = false`.
- **Protocol additions**, all optional fields: `hello.replay` (`-p` sends
  `false`: it wants no history), and `approval` and `max_requests` in
  `turn.send`. The last two replace the daemon arguments of 8.1: `-p` may join
  a daemon that a TUI started, so the policy belongs to the turn.
- **`daemon.upgrade` is `unknown_method`** and `upgrade.exec` isn't announced
  until 5a. An event over 8 MiB is replaced by a notice, because a longer line
  would cost the client its connection. A new value of an enum (a state, an
  outcome) is not additive and needs a version bump; only `closing.reason`
  accepts unknown ones.
- **Start.** The daemon calls `setsid` itself, so capy needs no `unsafe`
  `pre_exec`. Its stdout is a pipe to the client until it is ready: why it
  can't start (a damaged journal, a refused socket directory) reaches the user
  as is. The client waits 10 seconds in all, not 5. A thread that is locked
  while no `run/<id>.json` shows up for a second belongs to an embedded capy
  and is reported as in use.
- **End.** The daemon removes its files while it still holds the lock, so it
  can't remove a successor's. `SIGTERM` records the turn as `interrupted`,
  like a crash. A daemon that starts also sweeps the files other dead daemons
  left (each only with that thread's lock held).
- **No `umask(077)`** (section 9): the user's files that tools write would
  inherit it. The socket is `chmod`ed to `0600` inside a `0700` directory.
- **Lifetime.** A thread that isn't saved (nothing said yet, or
  `persist = false`) is never lingered for: nobody could name it again.
  Quitting the TUI during such a turn cancels it. A daemon whose first client
  never comes leaves after 30 seconds. `--exit-when-done` is a linger time of
  zero. An approval waits its 24 hours only while no attached client can
  answer; a `-p` client doesn't count.
- **Panics** are logged. Only a crash of the session ends the daemon, not one
  of a single connection.
- **Quitting** (`src/ui/goodbye.rs`) prints
  `To continue this thread:  capy -r 0193a5b2c4d1`, or, while a reply or a
  background task goes on in the background process,
  `This thread is still running in the background.` and
  `To go back to it:  capy -r 0193a5b2c4d1`. It names the thread that is open,
  by its whole id if another one shares the short one, and starts with
  `CAPY_HOME=…` when the threads aren't in `~/.capy`. It says nothing if capy
  couldn't open the thread again: nothing was sent, it isn't saved, it was
  deleted, or its directory is gone. Without a connection to the process it
  doesn't claim that anything runs.
- **When the daemon goes away** the TUI says so and keeps the screen; `/new`
  and `/resume` work. `-p` fails.
- **`/update` with a daemon** restarts only the client. It is still refused
  during a turn, and its state file and command line are unchanged.
- **Settings for tests:** `CAPY_DAEMON_LINGER_MS`,
  `CAPY_DAEMON_FIRST_CLIENT_MS`, `CAPY_DAEMON_APPROVAL_MS` and
  `CAPY_DAEMON_WRITE_MS`. There is no `[daemon]` table in `config.toml` yet.
- **Left for phase 3:** reconnecting (`resume_after` works, no client sends it
  yet; the TUI should then also send `client_msg_id`), respawning after a
  crash, the embedded fallback, `[daemon]` and `CAPY_NO_DAEMON`,
  `capy attach`, `capy threads stop`, `-p --detach`, `-p` serving its socket,
  the live state from `run/<id>.json` in listings, and `/update` during a turn.
  The TUI wakes every 100 ms while attached to a daemon, because events can
  come at any time; a wake-up from the reader task would be better.

### Phase 3: thin TUI by default

- Default transport becomes the background daemon, with the embedded fallback
  of section 1.8. `CAPY_NO_DAEMON` and `[daemon] enabled`.
- Client reconnect with `resume_after`, crash detection and respawn
  (section 1.7), the detach hint on quit, `capy attach`, `capy threads stop`,
  live state in `capy threads` and `/resume`.
- `capy -p`: embedded daemon that serves the socket, `--detach`, `--resume`.
- Tests: kill the daemon mid-turn and check the UI text and the repaired
  journal. Detach during a long scripted turn, reattach, the result is there.
  A TUI watches a `-p` run. Fallback when spawning is made to fail. A
  terminal-level smoke test of the TUI against a scripted thread.
- Ships: threads keep running when the terminal closes.

**As built** (where the code differs from or adds to the text above):

- **The client** (`src/client.rs`). One task per client, the link, owns the
  connection and the requests without a reply. It gets a lost connection back
  through the `Dial` trait (`daemon/spawn.rs`; tests have their own), and reports
  everything in one ordered channel: `Event`, `Reconnecting`, `Restored`, `Down`.
  Only `reconnect` in `closing` matters to it, not the reason.
- **Reconnecting** (1.7, 4.5, 5.5). There is no fixed 2 second wait before the
  lock is probed: each attempt tries the socket, then the lock, and starts a
  daemon as soon as nobody holds the lock. Requests without a reply are sent
  again, except `daemon.shutdown`; those refused with `upgrading` too. After
  `closing` the client reads to the end of the old connection first, because a
  reply may still come. A thread that has less than the client saw (its last
  records never reached the disk) is replayed whole and shown anew.
- **A client gives up** after three connections in a row that broke within 10
  seconds, or when no daemon can be started. After an orderly end
  (`threads stop`, the end of a `capy -p`, idle) it doesn't try at all. In both
  cases the screen stays, and the next message connects again and starts a daemon
  if there is none.
- **What the user sees.** `reconnecting…` on the input box's border, after 0.3
  seconds. A crash is one line, written once the thread is back:
  `⚠ capy's background process for this thread stopped unexpectedly and was started again (see …)`,
  followed by the journal's `⚠ interrupted: …` and
  `Send a message (for example “continue”) to pick it up`.
- **Messages without a connection.** One message, answer or cancel is held until
  the connection is back; a second message stays in the input box. Quitting
  before it was delivered says `Your last message was not sent.`
- **No polling.** The TUI waits for the terminal (crossterm's `EventStream`, read
  by a task), the client and the next animation at once, and draws session events
  at most every 40 ms. An idle TUI takes no CPU time, except for a look at the
  update watcher every 5 seconds.
- **`capy threads stop ID`** cancels a running turn; it does not ask for
  `--force` first. `--force` is
  for a process that doesn't answer: it is asked for 3 seconds, then gets
  `SIGTERM`, then `SIGKILL`.
- **Live state:** `idle`, `running` or `waiting for approval`, plus the version if
  it is another one. A thread open in a TUI without a background process has no
  run file and is `in use`. `--json` has `live`, `state`, `pid` and `version`.
  `threads rm` of a thread whose daemon lingers says how to end it.
- **`capy -p`** serves its socket through `daemon/host.rs`, unless the thread
  isn't saved or daemons are off. With `--resume` or `-c` it joins the process
  that has the thread. `--detach` needs daemons and a saved thread.
- **Fallback** (1.8). Only when starting capy or changing threads, and it stays
  for that TUI. A TUI that is already attached doesn't become the host.
- **`CAPY_DAEMON=1`** only concerns `capy -p` now: it runs its task in a daemon
  and waits for it. It is there for the tests. `CAPY_NO_DAEMON=1` wins.
- **A thread that isn't saved** outlives its last client by 2 seconds, so that a
  client whose connection broke finds it again.
- **`/update`** is refused during a turn only if the turn would be lost: without a
  daemon, or in a conversation that isn't saved. `exec` is `execv` (`src/exec.rs`),
  as in the daemon, so a failed one leaves `SIGPIPE` alone.
- **Too old a daemon** (4.3, rule 5): a client that starts says so on stderr and
  tries again every 2 seconds. `/resume` in an open TUI shows the text and
  doesn't wait.
- **Versions that can't start** (5.6). Two things count as a failed start: a
  daemon that dies without a message before its client is connected, and one that
  dies after an `exec`, before it had a client or ran for 5 seconds. The second
  leaves `switching` in `run/<id>.json`, which the thread's next owner finds. The
  first failure puts the version in `suspect` of `update.json`, the second in
  `bad`; a start that works removes it. When `current` is bad, the client says
  `Go back to the version before it: capy update --rollback`. A start that fails
  with a message (a damaged journal) says nothing about the version.
- **`[daemon]`** has `enabled` and `follow_updates`. `linger_minutes` (7.6) is not
  there yet.

### Phase 4: releases and client self-update

- Repo: `dist-workspace.toml`, the generated release workflow, the manifest
  and signing job, `install.sh`, README install section.
- New `src/update/{mod,check,manifest,install,keys}.rs`. CLI `capy update`
  and its flags. TUI: the toast, the border label, `/update`, UI state save
  and restore, client `exec` in place.
- `llm/config.rs`: `[update]`, `[daemon]`, `[threads]`. `CONFIG.md`.
- Tests: manifest verification (good signature, bad signature, wrong key,
  older version, skipped version, wrong URL prefix, wrong hash, oversized
  download). Install layout and the atomic flip against a local HTTP server
  through `CAPY_UPDATE_URL` with a test key. Rollback. Garbage collection
  keeps versions in use. UI state round trip. A release dry run on a
  pre-release tag before the first real one.
- Crates: `minisign-verify` (verify only, no dependencies), `sha2`, `semver`,
  `flate2`, `tar`. Not used: `self_update` (it queries the GitHub API and
  replaces the binary in place), `axoupdater` (tied to dist's installer
  layout), `self-replace` (nothing is replaced in place).
- Ships: `curl | sh` install and one-click client updates. Daemons pick up
  the new version when they next start.

**As built (client side, CLI first).** Where this differs from sections 6
and 7, this list describes the code:

- Built: `src/update/{mod,check,manifest,install,keys}.rs`, `capy update
  [--check | --rollback | --status]` and the hidden `--install-self`,
  `[update] mode / check_interval_hours / pin`, `install.sh`, dist config and
  the generated workflow, `release-manifest.yml`, `docs/release.md`.
- `auto` stages only in the round that verified the manifest; a later start
  just reports. The label, `/update` and the restart are in the next list.
- `latest.json` is built and signed by `examples/release_manifest.rs` (the
  `minisign` crate, a dev-dependency), not the `minisign` tool. It refuses to
  sign unless the result verifies against `src/update/release.pub`, the file
  `keys.rs` compiles in, so CI cannot publish a manifest no client accepts.
  The release key is Ed25519; the verifier also takes SLH-DSA.
- The signing job is dist's `global-artifacts-jobs`, so it runs before the
  host job creates the release and `latest.json` is published together with
  the archives. dist 0.34.0 generates that job's path as `$/.github/…`;
  `release.yml` carries a one-line hand fix and `allow-dirty = ["ci"]`.
- macOS: the release verifies the linker's ad-hoc signature (`codesign
  --verify --strict`) on each archive instead of re-signing, because
  re-signing after dist would change the archives after their checksums.
  Intel binaries come out unsigned, which Intel Macs and Rosetta accept;
  there only a broken signature fails.
  The same job runs every archive's `capy --version` on its platform and
  checks that the musl binaries are static.
- `pin` fetches that version's own manifest
  (`releases/download/v<pin>/latest.json`, uploaded with every release) and
  may go below the running version or `highest_seen`; the manifest must name
  exactly the pinned version.
- The manifest's `protocol` field is optional and not written yet; phase 2
  defines the protocol.
- `update.lock` is `File::try_lock`, polled so async code never blocks on
  it. Background checks give up when it stays held for a second; `capy
  update` waits up to 10 minutes.
- Garbage collection keeps `current`, `previous`, the running version (when
  managed) and every version named in `run/*.json`. It does not yet check
  that those daemons are alive; phase 2 must remove its `run/` files on exit
  (it already plans to) or GC keeps their versions.
- A development build is a debug build or an executable under a `target/`
  directory next to a `Cargo.toml`. `capy update --check` still works there,
  for testing with `CAPY_UPDATE_URL`.
- `update::home()` is `paths::Home` (`CAPY_HOME` or `~/.capy`), and the
  updater reads `[update]` from that root's `config.toml`, the same file
  `llm/config.rs` loads.
- `install.sh` also downloads the archive's `.sha256` to catch a damaged
  download; trust for the first install is still HTTPS to github.com.

**As built (client update in the TUI, embedded mode).** Section 6 without a
background process; phase 3 changes the restart target to `capy attach`:

- Code: `update::spawn_watcher` (noticing), `src/ui/update.rs` (news and
  label), `src/ui/restart.rs` (state file, `exec`, restore).
- **Noticing.** One task per TUI wakes once a minute. It runs a round when one
  is due by `update.json`, and otherwise only looks when the file's
  modification time changed. In `auto` mode a version that is known but not
  staged is no news there: another capy is installing it. If `update.json`
  can't be written, a process still checks only once per interval. The watcher
  doesn't run where background checks are off.
- **"Staged"** means `current` points at a version newer than the running one
  (or at the pinned one) and the install is managed. A rollback elsewhere
  removes the label. `/update` asks the disk again, so it also works when
  background checks are off.
- **Toast:** `capy 0.4.0 is ready. Click “↑ 0.4.0” or type /update.` It names
  the label's real text instead of “update”. During a turn it says "After this
  turn, click …". There is no line in the message area any more, except for a
  hint (`notify`, a failed install, installs capy doesn't manage), and that
  line waits for the end of a running turn. Toasts wrap on narrow screens, and
  long ones stay longer.
- **Label:** on a narrow border the model label shortens first, then the
  update label disappears.
- **`/update` with a draft:** `/update` alone on the first line is the command;
  the lines below it are the draft and are kept, images included. Typed into
  the command palette, it leaves the box as it was before the `/`. During a
  turn a line that was typed out stays in the box, and the palette stays open.
- **Restart.** First, with the TUI still up: run `current/capy --version` and
  write the state file, so most failures are only a toast. Then restore the
  terminal, stop the MCP servers and `exec`. The session is not closed first:
  between turns the journal is complete, and the thread's lock is released by
  `exec`. So after a failed `exec` the old client goes on with nothing lost
  (MCP servers are connected again).
- **`-r <id> --restore-ui <file>` and the state file are an interface between
  versions:** any older capy may restart into a newer one (or, with `pin`, the
  reverse). Add optional fields only; `format` is for incompatible changes. The
  writer's version is in `from`, not `version`, because garbage collection
  keeps every version a `run/*.json` names in `version`.
- **Scroll position and open rows** are stored by message and tool call of the
  thread, not by screen line, because local output is not replayed. For that,
  messages that aren't part of the thread are marked `local`.
- **A new thread** (no message yet) also gets its model and effort back. With
  `persist = false` the conversation is lost, as designed, and the new client
  says so.
- **State file checks:** a file that is damaged, has another `format` or was
  written by another pid is ignored with a warning. Only
  `run/ui-<own pid>.json` is ever deleted. If the thread can't be reopened, the
  new client starts a new one with the draft and a warning instead of exiting.

### Phase 5a: daemon upgrade at idle

- New `src/daemon/upgrade.rs`: the target rule, idle-point detection,
  preflight, the handover file, descriptor inheritance, `exec`, the `--adopt`
  start path. `closing` and client re-send. `capy update --rollback` talks to
  live daemons.
- MCP servers are restarted by the new image in this phase.
- Tests, with two real binaries (the second built with
  `CAPY_VERSION_OVERRIDE=0.99.0` into another target directory, run by
  `scripts/test-upgrade.sh` in CI): upgrade while idle keeps the pid and the
  socket. An upgrade requested mid-turn waits, and the scripted stream and a
  `sleep` under bash both finish first. A pending approval blocks the upgrade
  and survives a client restart. A message sent during the switch arrives
  once. Preflight failure and `exec` failure leave the old daemon serving. A
  new image that cannot read the handover starts cold. Old client against new
  daemon and the reverse.

**As built** (where the code differs from or adds to section 5):

- **Which version** (5.4). The two sentences of the rule disagreed about
  `current` while a client is attached. The code follows the bold one: with
  clients attached only their versions count, so a daemon never gets ahead of
  the client the user is looking at. `current` counts when nobody is attached
  and a client has been there before. A client counts only while attached,
  except one that was turned away for its protocol: it is remembered and told
  `will_upgrade: true`.
- **What is not followed:** versions in `skip` or `bad` of `update.json`, and
  after a switch on request to an older version everything up to the version it
  left (`floor` in the handover). Otherwise a window that still runs the
  abandoned version would pull the daemon back up.
- **Idle point.** Also not while a `capy -p` client is attached: its turn is
  about to start or just over. A daemon with `--exit-when-done` never follows,
  it leaves anyway. A conversation that is only in memory (`persist = false`, or
  a journal that couldn't be written) is never given up: such a daemon stays on
  its version until it ends.
- **The preflight comes first, before anything is refused.** It can take
  seconds, and until it has passed the daemon works as usual. Then one step of
  the session does 1, 2 and 4 of 5.5: if no turn runs, sync, refuse from now on,
  send `closing`. A message is taken before that step, and then the upgrade
  waits for its turn, or it is refused or never read. `turn.send`,
  `thread.set_model` and `daemon.shutdown` are refused with `upgrading`.
- **A switch keeps clients away for about 0.1 s**, plus up to 2 s if an MCP
  server doesn't stop when its input is closed. Connecting never fails
  meanwhile. After it, clients with a screen that had been attached get the
  `notice` "Background process updated to X" when they are back.
- **Failure.** A failed preflight changes nothing. A failed `exec` costs the
  clients one reconnect and restarts the MCP servers. Both are a `notice` and a
  log line. A version that failed is tried again every 5 minutes, without
  another notice. `exec` is `execv` from the `nix` crate, because
  `Command::exec` resets `SIGPIPE` before it tries: after a failure, the next
  client that hangs up would end the daemon.
- **Handover file:** `format`, `thread`, `from_version`, `floor`, `clients`,
  `linger_deadline_ms`, `model` (for a thread without a message, which is in no
  journal), `efforts` and `last_approval`. No `mcp`: the servers are restarted
  (owner decision 9), so a message sent before they are connected goes without
  their tools, as after any start of a daemon. Only the three descriptors of the
  command line are inherited; every other one is close-on-exec.
- **The executable** must be a file owned by the user or root that not everyone
  can write to (section 9 said the user only; a system-wide install belongs to
  root).
- **Protocol:** `daemon.upgrade`, the `upgrade.exec` capability, the error code
  `upgrading`, the closing reason `upgrade` and `upgrade` in `daemon.status` (the
  pending version). All are additive under 4.3, so the version stays 1. A session
  without a daemon answers `daemon.upgrade` with `unknown_method`.
- **Rollback** (7.7) asks each live daemon on the abandoned version and says how
  many will switch and which can't be reached. A daemon can't go back to a capy
  from before this phase, which has no `--preflight`: it stays on its version
  until it ends.
- **Garbage collection** keeps the version in a `run/<id>.json` only while that
  thread's lock is held.
- **What a client has to do** when `closing` has `reconnect: true`: connect to
  the same socket again with `resume_after`. A request without a reply was not
  carried out, unless its reply came after `closing`; a `turn.send` with a
  `client_msg_id` can always be sent again.
- **`CAPY_VERSION_OVERRIDE`** is read when capy is compiled, never when it runs.
- **Settings for tests:** `CAPY_DAEMON_PREFLIGHT_MS`, `CAPY_DAEMON_RECHECK_MS`.
- **Left for phase 3, and done there:** filling `bad` in `update.json` (5.6) and
  `[daemon] follow_updates`.
- **CI:** the workflow (`.github/workflows/ci.yml`, added after this phase) runs
  `scripts/test-upgrade.sh`.

### Phase 5b: MCP server adoption

- Start with a spike using the MCP branch's `examples/fake_mcp_server.rs`:
  adopt a server across `exec`, call a tool, compare pids.
- New `src/daemon/procs.rs`. `mcp.rs` spawns through it and can start from
  adopted pipes with `serve_directly`.
- Tests: pid unchanged and a call works after the upgrade. A server that
  holds a counter keeps it. Adoption failure falls back to a restart. A
  changed server configuration restarts only that server. No leaked
  processes after the daemon exits.
- May be dropped if the spike disappoints (section 5.7).

### Risks

| Risk | Mitigation |
| --- | --- |
| Phase 1a touches most of `ui.rs`. | No behaviour change in that PR. The existing UI tests are the safety net. |
| Stale environment: a daemon keeps the environment it was started with (keys, `PATH`). | Documented. `capy threads stop` and the linger timeout bound it. |
| Old daemons linger on old versions. | One-step protocol compatibility, the frozen handshake, `capy threads` shows versions. |
| A bad release whose daemon cannot start. | Preflight before `exec`, `bad` list, rollback, cold start is the ordinary start path. |
| musl builds fail on a C dependency. | Proven in the first release PR. Fallbacks in section 7.5. |
| The signing key leaks from CI. | Protected environment, tag-only workflow, rotation slot in the binary. See open question 3. |
| Plain-text transcripts on disk. | `0700`, retention, `capy threads rm`. See open question 6. |

### Open questions for the owner

1. **Daemon per thread.** This document chooses one daemon per thread over
   one shared daemon per user (sections 0 and 5). It is simpler and makes the
   upgrade guarantee straightforward, but it is not the opencode shape, and
   `ps` will show one `capy daemon` per live thread. Agree?
2. **Quitting while a turn runs.** Proposed: the TUI detaches, the turn
   continues, a hint is printed. The alternative is that quitting stops the
   turn unless asked otherwise. Which default?
3. **Signing key custody.** Proposed: a password-protected minisign key in a
   protected GitHub environment, signing in CI. Safer and more work: the
   owner signs each release's manifest by hand. Which?
4. **Update default.** Proposed `mode = "auto"`: download and stage quietly,
   the user clicks to restart, daemons follow at idle. Or `notify` by default?
5. **macOS Developer ID and notarization.** Needs a paid Apple developer
   account. Only matters for browser downloads. Do it now, later or never?
6. **Transcripts.** Conversations are stored in plain text for 90 days by
   default. Is that default right, and is an opt-out (`persist = false`,
   losing resume and crash recovery) wanted?
7. **`capy -p` default.** Proposed: embedded (no process left behind, Ctrl+C
   stops it), `--detach` for background runs. Or daemon-backed by default?
8. **Approvals with nobody attached.** Proposed: wait up to 24 hours, then
   deny. Or deny at once when no client can answer?
9. **MCP adoption (phase 5b).** It is the most intricate part and protects
   only stateful stdio servers during an idle-time upgrade. Build it, or stop
   at 5a and restart MCP servers on upgrade?
10. **Linger time.** 10 minutes for an idle daemon with no client. Longer
    keeps MCP servers warm for a quick return, shorter frees memory sooner.

### Owner decisions (2026-12-21)

All ten open questions are settled as follows. Where this differs from the text above, this list wins.

1. **Daemon per thread:** accepted.
2. **Quitting while a turn runs:** the TUI detaches, the turn keeps running, and a one-line hint says how to reattach.
3. **Signing key:** a password-protected minisign key in a protected GitHub environment; CI signs the manifest on tag builds.
4. **Update default:** `mode = "auto"`: download and stage in the background, the user clicks to restart the client, daemons follow at their next idle point.
5. **macOS notarization:** not planned. No capy-managed channel sets the quarantine attribute (install script via curl, self-update over HTTP, npm, cargo). The README tells users to install with the script rather than a browser download. Revisit only if browser downloads matter.
6. **Transcripts:** stored in plain text, kept 90 days by default, with `[threads] persist = false` to opt out (which disables resume and crash recovery).
7. **`capy -p`:** embedded by default (no process left behind, Ctrl+C stops it); `--detach` runs it in a background daemon.
8. **Approvals with nobody attached:** wait up to 24 hours, then deny. (`capy -p` keeps its deny-and-continue policy.)
9. **Phase 5b (MCP adoption):** not now. Stop at 5a: MCP servers are restarted by the new image while the thread is idle. 5b may be revisited later.
10. **Linger:** 10 minutes.

Distribution: GitHub Releases on `musicq/capy-cli` is the primary channel. npm and Homebrew may be added later; installs they manage are only notified about updates (section 6.3).

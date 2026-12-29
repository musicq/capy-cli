# Sub-agents

Goal: the main thread gets answers without the searching and reading that led to them, and several questions can be
worked on at the same time.

A sub-agent is a second conversation with a model, in the same workspace. The main agent writes its task, and gets back
one report. Steps 1 to 4 of section 13 are built: `explore`, in the TUI and in `capy -p`. The rest is a plan.

## 1. What it is for

What users gain:

- **A thread that lasts longer.** "Where do approvals expire, and who calls that?" can take 12 requests and 40,000
  tokens of files. The main thread keeps a report of about 1,500 tokens. Compaction comes later, and there is less in
  the context to distract the model.
- **Less waiting.** Up to four questions at once, and the user can go on talking.
- **A fresh look.** A reviewer that didn't write the code doesn't share its assumptions.

It isn't cheaper in general (section 11), and it doesn't make one change faster. Anthropic says that [most coding tasks
have fewer parts that can really run in parallel than research has][a-multi].

| Use one | Don't |
| --- | --- |
| The answer needs many files, and only the answer matters afterwards | The file or name is known: `read_file` or `grep` is faster and cheaper |
| Several questions that don't depend on each other | The next step needs what was read, for example to edit it |
| A review of a finished change | A small task, or one that needs what was said in the conversation |

The tool's description says this in capy's own words, and also that:

- the sub-agent sees nothing of the conversation, so the prompt has to have the goal, what is known already, where to
  look, and what the report should contain;
- the main agent must not do the same work itself meanwhile, nor ask how far it is;
- when only the report is missing, it says so in one sentence and ends its reply. The report starts the next turn.

The description alone wasn't enough: no model that was tried started one (section 13). They are told to look before they
act, so they begin to search, and then it is too late. So the system prompt ends with a short section, "Sub-agents", that
makes them decide who reads before the first search. It is there only when the tool is.

`explore` may be used whenever this fits. `general` only when the user, `AGENTS.md` or a skill asks for a sub-agent.

- *Rejected: never without being asked*, as [Codex][cx-spec] does. Reading can't break anything, and users who don't
  know the feature would never get it.
- *Rejected: `general` whenever the model likes.* It costs the most, and it writes files that the main agent then
  doesn't know.

**The smallest version worth releasing** has only `explore`: several at once, a row in the messages, `/tasks`, stopping,
cost in the total. It has no approvals and no conflicts over files, and by Cognition's
account [most systems with several agents][cog-2] stop there.

## 2. The tool

`agent` takes `title` (3 to 6 words, for the user), `prompt`, and `model` when the user wants another one (section 3).
From step 5 on it also takes `kind`; as long as there is one kind, there is nothing to choose. It returns at once:
`Started as agent 3`. The number comes from the same counter as background tasks, so "3" means one thing in a thread,
and the `task` tool works on it: `output` gives the full report, or what it has done so far, and `stop` stops it.

**Waiting is ending the reply.** There is no call that waits: steers go out only between requests, so a call that takes
five minutes would block them. The end of a sub-agent reaches the model as the end of a command does: with the next
request if a turn is running, otherwise by starting a turn.

One rule is new. In an idle thread, the turn starts when *all* sub-agents started in the same turn have ended. Otherwise
three that end a minute apart cause three replies, of which two say "still waiting". One that waits for an approval
counts as running. A message from the user takes along the reports that are there.

- *Rejected: a `wait` call* as in Codex. See above.
- *Rejected: a blocking call that moves to the background on a steer*, like `bash`. Calls run one after another, so
  several sub-agents would need a second way to run calls, for the same result.

## 3. What it gets

| | `explore` | `general` |
| --- | --- | --- |
| Tools | `read_file`, `ls`, `glob`, `grep`, and the web tools if the thread has them | all of the main agent's, except `agent`, `task` and background commands |
| MCP | none | the same servers and connections, with the same approvals |
| `AGENTS.md` | no | yes |
| Skills | no | the list, as in the main thread |
| Folder, date, git state | yes | yes |
| Model and effort | the thread's, or the one the user asked for | the same |

Both get a short system prompt of their own: what a sub-agent is, that nobody can answer it, and what a report looks
like. The rest comes from the snapshot that the thread took at its start. Neither gets the conversation, its images or
its summary.

**Read-only means no shell.** `tools::risk` is a list of patterns, not a sandbox, so a kind with `bash` could write. The
price is that `explore` can't use `git log`. MCP servers can say that a tool only reads, but capy doesn't read that, and
couldn't check it.

- *Rejected: `bash` with an instruction not to write*, as Claude Code's and OpenCode's explorers have it. They do so
  with permission rules that capy doesn't have.

**The same model, unless the user says otherwise.** Without `model` a sub-agent gets the thread's model and effort. That
always has a key, the window fits, and the results are what the user expects from the model they chose. capy starts with
DeepSeek Flash, where a cheaper one would save almost nothing. With Claude it matters: Haiku 5.5 takes an `explore` run
from $0.20 to $0.01.

The main agent sets `model` only when the user clearly asked for it, in the conversation or in their `AGENTS.md`: "use
Haiku for the searches", "use a cheaper model for searching". It never does so on its own, and the tool's description
says that. A model would guess at names, so:

- **The list is in the tool's description**, with prices, the cheapest first. It has the models that capy has a key for.
  One that runs on the `ant` login is listed only when the thread's own model does too: whether the login works is known
  only once it is used.
- **It doesn't cost the cache.** The list depends on the config, which is read when the process starts, and on the
  thread's model. Each model has a cache of its own, so `/model` starts a new one anyway. A key that is added later is
  there after a restart, as it is for `/model`.
- **It can be out of date in one way**: when a thread goes on in a new process with another config. Then the description
  is new as well, and costs the cache once.
- **A wrong name starts nothing.** The name has to be one of the list, as `provider/id` or as the id alone when only one
  provider has it. The error says whether capy doesn't know the model or has no key for it, lists the valid names, and
  tells the model to ask the user rather than take another one. Nothing is ever switched silently.
- **Its effort** is the one the user chose for that model in this thread, or else the model's default. The thread's
  effort isn't carried over: `xhigh` means something else, or nothing, for another model.

The row begins with the model's short name when it isn't the thread's (`haiku 5.5 · 0:24 · …`), and the page always
names model and effort. Every request is counted under the model that answered it, so the cost is right with any
mixture. Switching the thread's model changes only sub-agents that start later.

- *Rejected: a list in the system prompt or in a message.* The system prompt is frozen with the thread, so the list
  would be stale after a change of the config. A message can be compacted away.
- *Rejected: an `enum` in the schema.* Some services refuse a call outside it with an error that says less than capy's,
  or force the model to pick one of the names, which would be a silent switch.
- *Rejected: words like `cheap` instead of names.* The user couldn't say which one, and the prices are in the list.
- *Rejected: a cheaper model by default.* A weak explorer that misses something costs more than it saves, and it may
  need another provider's key.

**No questions to the user.** It ends with its question in the report, and the main agent asks or answers. Claude Code
and OpenCode's `general` do the same.

## 4. Files

Everybody works in the same folder. At most **one** sub-agent that can write runs at a time; `explore` runs beside it. A
second `general` is refused, with the number of the first.

The main agent *can* write meanwhile. It is told not to touch the files it handed over, but it isn't stopped: the user
may ask for something else in between, and a check on `edit_file` alone would miss `bash`. What protects the files is
what protects them today: `edit_file` changes nothing when the text it looks for isn't there. `write_file` does
overwrite.

The report of a sub-agent that can write ends with a list from capy: the files that its `edit_file` and `write_file`
calls changed, and whether it ran commands, which may have changed others.

- *Rejected: several writers with separate files*, as Codex advises. Nothing checks it, and [Cognition][cog-2] in
  2026 still advises that writes stay single-threaded.
- *Later: git worktrees.* Tools resolve paths against the process's own folder, so each would need a folder of its own
  first. Then come copying what isn't committed, building from nothing, and merging.

## 5. Approvals

A sub-agent asks through the same panel, which names it. It has the main thread's policy and never more rights.

| Answer | What happens |
| --- | --- |
| Allow | The call runs |
| Deny, Esc | Only this call is refused. The sub-agent is told not to work around it, goes on, and has to mention it in the report. After 8 it is stopped (today's limit in `capy -p`) |
| None for 24 hours, and nobody attached | Refused, as today |

In the main thread a denial ends the turn, so that the user can say what to do instead. A sub-agent can't be told, so
this differs.

Two changes to what exists:

- **More than one may ask.** The session holds one approval, inside the running turn. It needs a list, and `state` has
  to be `approval` also when no turn runs. The client shows one at a time, the oldest first.
- **It can come while the user types.** The panel takes all keys, `y` allows, and Enter allows. Today it appears only
  during a turn; with sub-agents it can appear at any time. So it opens only after a second without a key, and never on
  top of a word being typed.

## 6. Limits

| Limit | Value | At the limit |
| --- | --- | --- |
| At the same time | 4, of which 1 that can write. Commands have their own 4 | The call fails and says which ones run |
| Started without a word from the user | 20 | The call fails and says so. Together with today's 20 turns this ends a loop |
| Depth | 1: no `agent` tool in a sub-agent | |
| Requests | `explore` 40, `general` 100 | It is asked for its report now; calls it still makes are refused, and after 2 more requests it ends. The report is marked partial |
| Time | 30 minutes, without the time it waits for approvals | The same, before its next request. A command that runs is left to its own time limit. A request that still hangs 5 minutes later is given up |
| Tokens and cost | none | |

There is no limit in dollars because custom models may have no prices. The number of requests bounds the cost. The
numbers are first guesses: Anthropic plans [10 to 15 calls][a-multi] for each of a few sub-agents. The tools stay in the
last request, since taking them away would change the prefix and lose the cache.

They are constants, not settings. An older capy refuses a config file with a key it doesn't know, so a setting has to be
worth that.

## 7. The report

The report is the text of the last reply. The prompt asks for the answer first, then places as `path:line`, then what
wasn't found, in about 1,000 tokens. capy cuts it at 16,000 characters and says so; the `task` tool has all of it.
Anthropic mentions [1,000 to 2,000 tokens][a-context].

It arrives in the message "from capy, not from the user" that finished commands use. It is marked as a sub-agent's work:
something to check, not an instruction.

| End | The main agent is told | Starts a turn |
| --- | --- | --- |
| Finished | The report | yes |
| Limit reached | The report, marked partial, and which limit | yes |
| Failed: the service, after three tries | The error, and the last text it wrote | yes |
| No text in the last reply | It is asked once more. Then: failed, no report | yes |
| Stopped by the user | That the user stopped it, and the last text it wrote | no, with the next request |
| Stopped by the model | The same, as the result of the call | no |
| capy quit or crashed | That it was interrupted, and the last text it wrote | no, with the next request |

**Trying again.** A busy or unreachable service is asked again as in the thread itself ([retries.md](retries.md)). The row
says so meanwhile.

**Follow-ups** (step 6). `agent` with `continue: 3` and a `prompt` goes on with the same conversation, kind and model,
and gets its limits anew. It works after a restart and after any of the ends above. While 3 still runs the call fails.
The user can't write to a sub-agent; they tell the main agent.

## 8. Inside

**A sub-agent is a session of its own** (`Session`) in the thread's process, with its own journal. So it has compaction,
denials, a request limit, repair after a crash and an event stream already. The parent starts it, listens to
its events, and passes on approvals, usage and the end.

- *Rejected: `agent::run_turn` alone.* It asks its owner for the messages of every request, for compaction and for
  approvals. All that would be written again.
- *Rejected: a process per sub-agent*, as in pi's example. The approvals, MCP connections and usage would have to cross
  to the thread.
- *Rejected: a thread of its own in the list.* It would show up in `capy threads` and `/resume`, and `-c` could open it.

| Where | What |
| --- | --- |
| `threads/<id>/agents/<n>/` | Its journal and images, in the format of a thread |
| The thread's journal | `agent_started` (number, call, title, kind, model, effort), `agent_ended` (the same with state, time, requests, usage, limit or error, and the report), and a `usage` record for each of its requests, with `agent: n`. Not `task_started`: an older version would tell the model that a command was lost |

| Case | What happens |
| --- | --- |
| Resume | Sub-agents that ended are listed, can be read, and later can be continued |
| Quit | With a background process they go on, as commands do, and capy prints how to go back to the thread. Without one capy asks, then stops them |
| Crash | A sub-agent can't outlive the process, so it is `interrupted`, never "unknown". Its journal is repaired like any thread's. Nothing starts again by itself |
| Compaction in the sub-agent | At the same percentage as in a thread. Its task stays, among the user's own words |
| Compaction in the main thread | The checkpoint lists those that run, and the last 10 that ended, with number, kind and title. Reports are part of what is summarized |
| `capy threads` | No rows of their own. `tasks` counts them, and `state` is `approval` when one asks |
| `rm`, pruning | They go with the thread's folder. This also works in older versions |
| New version | The process switches when nothing runs, as with commands. A sub-agent that asks for approval holds it up |
| Older version opens the thread | It skips the new records, shows a report as a message, and counts the tokens right, since `usage` is a record it knows. It may give a number out again |
| Thread that isn't saved | Everything stays in memory |

The context display stays the main thread's: a sub-agent's requests must not count there.

**While they run:**

| The user | What happens |
| --- | --- |
| Esc | Stops the main agent's turn. Sub-agents go on, as commands do, and a toast says so. As after any cancelled turn, their ends start no turn; the reports go with the next message |
| Enter, Tab | Steer and queue, for the main agent only |
| S on its page | Stops this one |
| `/compact`, `/model` | Work as usual |
| `/new`, `/resume`, `/update` | As with commands |

- *Rejected: Esc stops everything.* Esc often means "I want to say something first", and four half-done searches would
  be paid for and lost.

## 9. Clients

### Protocol

Additive, version 1, capability `agents`. A sub-agent is a task with a field `agent`: `{kind, model, effort,
other_model, turn, doing, requests, usage, limit, error}`; step 5 adds `approval`. `limit` (`requests`, `time`) says
that the report is partial, `error` that it failed. `command` holds the title and `exit_code` is 0 or 1, so that an
older client shows something sensible.

| Method or event | Change |
| --- | --- |
| `task.list`, `task.stop` | As they are |
| `task.output` | For a sub-agent: its task, a line for each call, its texts and its report, as text in `output` and one by one in `steps` (`prompt`, `text`, `call`, `gap`). Of a long work the task and the end |
| `task_started`, `task_ended` | As they are, with `agent`. New `stopped_by`: `crash` |
| `task_progress` | New, not durable, at most one a second for each sub-agent: the whole `task` |
| `approval_requested` | Gains `agent: {id, title}` |
| `usage` | Gains `agent`. The snapshot has the same tokens in `agents_usage`, by model |
| `task.watch`, `task.unwatch` | Step 8: the sub-agent's snapshot and then its events, to this client only |

Streamed text isn't sent to all clients. Four sub-agents would fill the queue of a slow one.

An older client that is attached to a newer process ignores an approval while no turn runs. `capy threads` shows that
the thread waits.

### `capy -p`

The process ends with the turn. So when the model ends its reply while sub-agents run, the turn stays open until all
have ended, and goes on with their reports. The `agent` call itself is the same as in the TUI. Calls that need approval
are refused, or run with `--allow-risky`, as in the main thread. (`explore` has none: it can only read.)

The session does the waiting, for every turn that came with a policy instead of a user. So it is the same with
`--detach` and in a thread that another process has. There the turn waits only for the sub-agents it started itself, not
for those of the user's turns, and a message from another window is dealt with at once instead of after them.

The model has `task` too, with a description that is only about sub-agents: a report that was cut names it.

- `stream-json` gains `agent_started` and `agent_ended` (`id`, `title`, `kind`, `state`, `partial`, `requests`, `usage`,
  `duration_ms`; `agent_started` has `model` instead of the last five, and `agent_ended` has `error` after a failure).
  What a sub-agent does in between isn't printed.
- In the result, `usage` and `cost_usd` include them, and `agents` says how many there were. `cost_usd` is summed by
  model.
- `turns`, `tool_calls` and `--max-turns` count only the main agent. When it has no request left to read the reports
  with, the turn ends as it does before any request too many, without waiting for them.
- Whatever ends the turn early stops them, and only then the turn ends: Ctrl+C, `--max-turns`, an error. What they used
  until then is in the result.

### The TUI

| Where | Text |
| --- | --- |
| Row, just started | `◆ agent  Find where approvals expire` · `starting…` |
| Row, running | `0:24 · 86.4k tokens · grep  expire_approval  in src` |
| Row, thinking or writing | `0:31 · 97.0k tokens · thinking` or `writing` |
| Row, asking | `0:40 · 120.3k tokens · needs approval` |
| Row, being stopped | `stopping…` |
| Row, another model than the thread's | its short name as well: `haiku 5.5 · 0:24 · …`, ended `done · haiku 5.5 · 1:12 · …` |
| Row, ended | `done · 1:12 · 340.2k tokens`; also `partial`, `✗ failed`, `stopped`, `interrupted` in front |
| Line at the end | `✓ agent 3 finished · 1:12`, `✓ agent 3 finished with a partial report · 30:00`, `✗ agent 3 failed · 0:18`, `■ agent 3 was stopped · 0:40`, `■ agent 3 was interrupted: capy stopped while it ran` |
| Input box, top border | ` 1 agent running · 0:24 `, ` 3 agents running `, ` 3 agents, 1 task running `; short: ` 4 running ` |
| `/tasks` | number, `agent  Find where approvals expire`, `running 0:24`; `needs approval 0:40` |
| `/tasks`, empty and keys | `nothing has run in the background in this thread yet`; `↑↓ choose · Enter open · Esc close` |
| Its page | Title `Tasks › Agent 3` (after `Command Palette ›`). First line `explore · deepseek-flash high · running, 0:24 · 7 requests · 86.4k tokens · $0.01`. Keys `↑↓ scroll · S stop agent · Esc back` |
| Approval | Title `Agent 5 needs approval`, below it `Update the parser tests`, then today's lines. With more: `1 more waiting` |
| Quitting, without a background process | `2 agents and 1 task are still running, and quitting stops them`; `Stay` or `Stop them all and quit` |
| Esc | Toast `Stopped. 2 agents are still running · /tasks` |

- Time runs from the start and includes waiting. Tokens are everything its requests took, cached input too: the same
  count as on the border, so the numbers add up. It isn't the size of its context.
- The row is a kind of message of its own. As a tool call it would be folded away when the turn ends, while it still
  runs. It stays where the call was and goes on changing after the turn.
- The row is two lines high in every width: a long state ends in `…`. Under the mouse the title is underlined.
- A fifth sub-agent that was refused stays an ordinary failed call.
- A click on the row opens the page. The messages have no cursor, so from the keyboard it is `/tasks` and Enter.
- `S` stops at once, as for commands. The page shows the `steps` of `task.output`, asked for every second:
  the task, a line for each call with what came of it (`· 1 match`, an error in red), and the texts as Markdown. A text
  appears when its reply is complete. From step 8 on the page looks like a thread: text as it is written, and calls that
  open.
- The card on the border shows, below the total, `of which agents` with tokens and cost.

## 10. The user's own

Markdown files with a head, as in Claude Code: `name` and `description`, and the body is the system prompt. Many people
have such files already.

| | |
| --- | --- |
| Places | `.capy/agents/`, then `.claude/agents/`, from the workspace up to the git root; then `~/.capy/agents/`, then `~/.claude/agents/`. The first one with a name wins, as with skills, and `[skills] external = false` leaves out `.claude` here too |
| Limits | 50 files, each at most 128 KiB, and a description of at most 1,024 characters |
| When | Read when the thread starts, and kept with it |
| Built-in names | A file called `explore` or `general` replaces that one |

| Field | capy |
| --- | --- |
| `name`, `description` | Required. The description tells the model when to use it, and counts as the user's asking |
| `tools`, `disallowedTools` | Used. `Read`, `Edit`, `Write`, `Bash`, `Glob`, `Grep`, `WebSearch`, `WebFetch` and `mcp__…` are translated; capy's own names work too. capy can't keep a pattern such as `Bash(git *)`: in either list the whole tool is taken away, with a warning. Unknown names are left out with one too |
| `model` | A full name (`anthropic/claude-haiku-5-5` or the id), `inherit`, which is what applies without it, or `haiku`, `sonnet`, `opus`, `fable` for the newest that capy knows |
| `effort`, `maxTurns` | Used; `maxTurns` at most the limit above |
| `omitClaudeMd` | Used. Without it the file gets `AGENTS.md` |
| `permissionMode` | `plan` takes away all tools that can write. Others are ignored, as rights come from the thread |
| `isolation: worktree` | The file isn't loaded, with a warning: it would write into the user's folder |
| `skills`, `mcpServers`, `hooks`, `memory`, `background`, `color`, `initialPrompt` and the rest | Ignored, and listed by `/agents` |

The rule: what limits an agent is never silently ignored. Without `edit_file`, `write_file`, `bash` and MCP tools it
counts as read-only, and four can run. All others count as writing.

A project's files come from its repository, like `AGENTS.md`, which capy also reads without asking. They get no more
rights than the main agent. pi's example asks before it uses them, but there they decide more.

- *Rejected: a format of capy's own, or sections in `config.toml`.* Nobody could reuse anything.
- *Not read:* Codex's TOML files and OpenCode's `.opencode/agents`. Their fields for rights don't map to capy's.

## 11. Cache and cost

A sub-agent has other tools and another system prompt, so it shares nothing with the main thread's cache. The main
thread's cache stays as it is.

- **Claude:** capy asks for caching with one mark, at the end of the request. A second sub-agent of the same kind has
  the same beginning but another task, and [finds nothing at that place][a-cache]. A second mark at the end of the
  system prompt fixes it. It saves about one cent per sub-agent with Sonnet, and nothing for those that start at the
  same moment.
- **DeepSeek** [finds common beginnings by itself][ds-cache], from the third request on.
- **Waiting costs too.** Claude's cache lasts five minutes. When the main agent waits longer, its next request writes
  the whole thread again: $0.14 for 60,000 tokens with Sonnet.

Calculated from list prices, not measured. The task: 12 requests that read 40,000 tokens, a report of 1,500 tokens,
4,000 tokens of system prompt and tools (capy's smallest request today has 9,458 characters of them, some 2,700 tokens).
"Later" adds 30 more requests in the thread, which read again what the task left there.

| Thread before | Model | In the main thread | With a sub-agent | Later: main thread | Later: sub-agent |
| --- | --- | --- | --- | --- | --- |
| 60,000 tokens | DeepSeek Flash (peak) | $0.024 | $0.025 | $0.032 | $0.026 |
| | Sonnet 5.5 | $0.25 | $0.23 | $0.38 | $0.24 |
| | Opus 5.5 | $0.50 | $0.46 | $0.76 | $0.48 |
| 150,000 tokens | Sonnet 5.5 | $0.37 | $0.26 | $0.50 | $0.27 |
| 10,000 tokens, a small task (4 requests, 5,000 tokens) | Sonnet 5.5 | $0.036 | $0.067 | $0.055 | $0.075 |

**Measured** on 2026-12-24 with real keys, on Flask's source (9,600 lines), in a thread that had just begun. "Three" is
one message with three questions, so three sub-agents.

| Question | Model | In the main thread | With sub-agents |
| --- | --- | --- | --- |
| One, across five files | DeepSeek Flash | $0.008 to $0.015, 17 to 31 s | $0.026, 31 s |
| | Haiku 5.5 | $0.004 to $0.005, 17 to 21 s | $0.007 to $0.009, 31 to 36 s |
| Three | DeepSeek Flash | $0.014 to $0.024, 24 to 52 s | $0.044 to $0.046, 39 to 56 s |
| | Haiku 5.5 | $0.005 to $0.006, 27 to 29 s | $0.015, 38 to 39 s |
| | Sonnet 5.5 | $0.056, 19 s | $0.22, 41 s |

A sub-agent made 3 to 10 requests, fewer than the table above assumes, and cost about $0.01 with Flash, $0.005 with
Haiku and $0.055 with Sonnet. In a fresh thread and a project of this size, sub-agents cost two to four times as much,
and they aren't faster: models read several files in one reply anyway. What was calculated for a long thread wasn't
measured. The gain is what stays out of the thread.

So by calculation one sub-agent for a real search costs about the same at once, and less later. For a small task it costs nearly
double. With Haiku as `explore`, the second row is $0.05. The danger is number, not size: Anthropic's systems with
several agents used [about 15 times the tokens of a chat][a-multi].

## 12. What others do

Read on 2026-12-24: documentation, and code at fixed commits. None of it was run, and no code or prompt was taken. Codex
is under Apache 2.0, pi and OpenCode under MIT.

| | Claude Code | Codex | OpenCode | pi |
| --- | --- | --- | --- | --- |
| Has them | [Yes][cc] | Yes | [Yes][oc-agents] | [Left out on purpose][pi-readme]: build it or install a package. An [example extension][pi-ext] shows how |
| Started by | The model or the user | The model, [only when the user or a file asks][cx-spec]; the text for the newer version doesn't say that | The model or the user | The model |
| Waiting | In the background by default; `-p` can wait | Starts at once; a [wait call][cx-spec] | [Always in the background][oc-tool]; the end is a message | The call waits |
| Built-in kinds | Explore, Plan, general | [explorer, worker, default][cx-role]. The explorer's settings file is empty, so it isn't restricted there | [explore, general][oc-agents] | Four examples |
| Explorer has a shell | Yes | Yes | [Yes][oc-perm] | Yes |
| Rights | The parent's, with changes | The parent's; a role can only [take away][cx-role] | [Its own, not a part of the parent's][oc-perm] | Those of a new process |
| Approval | In the main thread, with the name. Esc denies the call only | [In the main thread, with the name][cx-approve] | Not looked at | None: the process has no user |
| At once | 64 | [6, or 4 with the main one][cx-limits] in the newer version | No limit found | [4, of at most 8][pi-limits] |
| Depth | 3 | [1][cx-limits] in the older version | [2 in the code][oc-depth]; the documentation says 1 and 2 | Not limited, as far as read |
| Same files | Worktrees if asked | Tells workers that they [aren't alone][cx-role] | Not addressed, as far as read | Not addressed |
| Follow-up | Yes, with the whole history | Yes | [Yes, also while it runs][oc-tool] | No |
| Own agents | [Markdown][cc] | [TOML][cx-files] | [Markdown or JSON][oc-agents] | Markdown |
| Cost in the total | Its usage page shows [the share of sub-agents][cc-costs] | Not confirmed | Not confirmed | [No][pi-limits-doc] |

**Against it.** Cognition's ["Don't build multi-agents"][cog-1] (June 2025): agents that work at the same time make
decisions that the others don't see, and the parts don't fit. It names one sound use, a sub-agent that only answers
questions. The [follow-up][cog-2] of April 2026 keeps that: what works is more minds, "while writes stay
single-threaded", for example a reviewer with a clean context. For capy this means that readers run in parallel and
writers don't, that the main agent stays responsible for the change, and that `general` comes second.

Anthropic, too, begins with [the simplest solution][a-effective]. Its [research system][a-multi] once started 50
sub-agents for a simple question, hence the limit of 20 and the "don't" column in section 1.

Where the decisions come from:

| Decision | Follows | Why, or why not |
| --- | --- | --- |
| Only the report comes back | All | |
| `explore` unasked, `general` when asked | Between Claude Code and Codex | Risk and cost differ |
| Returns at once, the end is a message | OpenCode, Claude Code | It is what background tasks do |
| One turn when all have ended | Own | Fewer replies that say nothing. None of the others was seen to do it |
| No shell in `explore` | Own | capy has no rules that would keep a shell from writing |
| `explore` without `AGENTS.md` | Claude Code | The main agent has read it and writes the task |
| The thread's model by default | Claude Code, Codex, OpenCode | |
| Another model when the user asked for one | Claude Code and OpenCode, whose tools have a `model` too; OpenCode's says never to use it unasked | Own: the names are listed with prices, and a wrong one starts nothing |
| One writer | Cognition | |
| A denial refuses one call | Claude Code | |
| 4 at once, depth 1 | Codex, pi | The terminal shows four at a glance |
| At a limit: a last request for the report | OpenCode, which takes the tools away | capy leaves them, for the cache |
| Report cut, full text in reach | pi in kind (50 KB) | A smaller cut: four large reports would undo the gain |
| Stored inside the thread's folder | Claude Code | Codex and OpenCode have a thread each |
| Files as in Claude Code | Claude Code | The skills already come from there |

## 13. Steps

Each works on its own. The first release is after step 3, the second after step 6, the third after step 8.

| Step | What | Tests |
| --- | --- | --- |
| 1 | The scripted model gets lines for one sub-agent (`"agent": "title"`), as several would take each other's lines | Two conversations at once each get their own lines |
| 2 | `explore` in the session: the tool, a child session with its own journal, limits, report, usage, one turn when all have ended, checkpoint, protocol | Four at once; the fifth and the 21st are refused; a 429 once and three times; each row of the table in section 7; a report over the limit; the context display doesn't change; the total does; a killed process; compaction with one running; `capy -p` doesn't offer it yet; a journal from this version read by the old reader; pruning; no switch of version while one runs; its tools can't write |
| 3 | TUI: row, border, `/tasks`, page, S, Esc toast, the question when quitting | Screens for each text above, wide and narrow; the row changes after its turn and isn't folded; attaching later shows the same |
| 4 | `capy -p` | The turn waits; output formats; cost with two models; Ctrl+C; `--max-turns` |
| 5 | `general`: approvals in a list, naming, one writer, list of files | Main agent and sub-agent ask at once; one asks in an idle thread; deny goes on; 8 denials; typing isn't taken as an answer; a second writer is refused; an old client |
| 6 | Follow-ups | After the end, a stop, a restart and a compaction; refused while it runs |
| 7 | The user's own, and `/agents` | Order of places; each field; a limit that can't be kept leaves the tool or the file out; missing key |
| 8 | A page that looks like a thread, with `task.watch` | Attach in the middle; a slow client; the end while it is open |

**The wording was tried with real models** on 2026-12-24, on a copy of Flask's source. With the tool's description alone,
no model started one for a broad question (0 of 9, in two versions). With the section in the system prompt:

| Asked for | Expected | DeepSeek Flash | Haiku 5.5 | Sonnet 5.5 |
| --- | --- | --- | --- | --- |
| Three broad questions in one message | One for each | 3 of 3 | 2 of 2 | 1 of 1 |
| One broad question | One | 1 of 4 | 3 of 3 | 0 of 1 (it read one file and was done) |
| One name, one known file, a small change | None | 8 of 8 | 4 of 4 | 2 of 2 |
| "Keep it cheap and quick" | `model` not set | 2 of 2 | 1 of 1 | |
| "Use Haiku", "on deepseek-v4-pro", a line in `AGENTS.md` | That model | 4 of 4 | 2 of 2 | |
| "Use a cheaper model" | A cheaper one | 2 of 2 | | 1 of 1 |
| A name that doesn't exist | Nothing starts, the user is asked | 2 of 2 | 1 of 1 | 1 of 1 |

Before the last change of the wording the wrong name was handled worse twice: the model said that it doesn't exist, and
then went on with the thread's model, or searched itself. All waited by ending their reply, and none asked how far it is.
Most then read again one to three files that matter, to check the report. Once Haiku named its own model without being
asked, which changes nothing, and stopped a sub-agent after five seconds to start it again.

Later, if there is a need: worktrees, talking to a sub-agent directly, a limit in dollars.

[a-multi]: https://www.anthropic.com/engineering/multi-agent-research-system
[a-context]: https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents
[a-effective]: https://www.anthropic.com/engineering/building-effective-agents
[a-cache]: https://platform.claude.com/docs/en/build-with-claude/prompt-caching
[ds-cache]: https://api-docs.deepseek.com/guides/kv_cache
[cc]: https://code.claude.com/docs/en/sub-agents
[cc-costs]: https://code.claude.com/docs/en/costs
[cog-1]: https://cognition.com/blog/dont-build-multi-agents
[cog-2]: https://cognition.com/blog/multi-agents-working
[cx-spec]: https://github.com/openai/codex/blob/1c4499ba49a6d4bbc2dc6e36f56fdb111abf7a45/codex-rs/core/src/tools/handlers/multi_agents_spec.rs#L782
[cx-role]: https://github.com/openai/codex/blob/1c4499ba49a6d4bbc2dc6e36f56fdb111abf7a45/codex-rs/core/src/agent/role.rs#L332
[cx-limits]: https://github.com/openai/codex/blob/1c4499ba49a6d4bbc2dc6e36f56fdb111abf7a45/codex-rs/core/src/config/mod.rs#L296
[cx-approve]: https://github.com/openai/codex/blob/1c4499ba49a6d4bbc2dc6e36f56fdb111abf7a45/codex-rs/tui/src/app/thread_routing.rs#L413
[cx-files]: https://github.com/openai/codex/blob/1c4499ba49a6d4bbc2dc6e36f56fdb111abf7a45/codex-rs/agent-roles/src/loader.rs#L78
[oc-agents]: https://github.com/anomalyco/opencode/blob/3b5005fb08b5fb394b6fa6ab26110531b56d92b0/services/site/src/docs/content/agents.mdx
[oc-tool]: https://github.com/anomalyco/opencode/blob/3b5005fb08b5fb394b6fa6ab26110531b56d92b0/packages/core/src/tool/plugin/subagent.ts
[oc-perm]: https://github.com/anomalyco/opencode/blob/3b5005fb08b5fb394b6fa6ab26110531b56d92b0/services/site/src/docs/content/permissions.mdx#L228
[oc-depth]: https://github.com/anomalyco/opencode/blob/3b5005fb08b5fb394b6fa6ab26110531b56d92b0/packages/core/src/session/subagent-depth.ts
[pi-readme]: https://github.com/earendil-works/pi/blob/ee5eb9e9cecff1d463c3a352a17bffb79a02cb26/packages/coding-agent/README.md#L19
[pi-ext]: https://github.com/earendil-works/pi/blob/ee5eb9e9cecff1d463c3a352a17bffb79a02cb26/packages/coding-agent/examples/extensions/subagent/README.md
[pi-limits]: https://github.com/earendil-works/pi/blob/ee5eb9e9cecff1d463c3a352a17bffb79a02cb26/packages/coding-agent/examples/extensions/subagent/index.ts#L38
[pi-limits-doc]: https://github.com/earendil-works/pi/blob/ee5eb9e9cecff1d463c3a352a17bffb79a02cb26/packages/coding-agent/examples/extensions/subagent/README.md#limitations

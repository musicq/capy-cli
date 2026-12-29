# Compaction

Goal: a thread can go on for as long as the user wants. Today it sends everything it has with every request, and when
that no longer fits the model's context window, every request fails.

Compaction replaces the conversation so far with a **checkpoint**: one message with a summary, the user's own words and
the last part of the conversation as text. The model goes on from there. Nothing is deleted: the journal and the screen
keep every message. `/compact` does it on request, and capy does it by itself when the conversation gets long.

The session does the work (sections 1 to 8), and clients only show it. Section 9 is what the TUI makes of it. Section 12
compares other agents, whose proven parts this design uses. Provider facts were checked on 2026-12-23.

## 1. When

| Trigger | When | Condition |
| --- | --- | --- |
| `manual` | `/compact`, while no reply runs | the thread has something to compact |
| `auto` | before a model request, also in the middle of a turn | the window is known, and it holds 400,000 tokens or is 80% full |
| `overflow` | the provider refused a request as too long, or the window filled up during a reply | `auto` isn't false; once per request; the window may be unknown |

```toml
[compaction]
auto = true   # false: only /compact. A request that is too long then fails with a message that says so
at = 80       # percent of the context window, 10 to 95. Without this line: 80, but at most 400,000 tokens

[[models]]
context_window = 200000   # tokens. Without it: no percentage and no automatic compaction
```

A percentage fits every window size, but 80% of a million tokens is late: a request with 800,000 costs twice as much as
one with 400,000, and answers don't get better there. So without `at` there is also a number. Clients get the mark as a
percentage of the window, rounded down: 40 for a million, and 57 for 700,000, where 58 would never be reached.

capy versions from before this refuse a config file with keys they don't know and
start with the built-in settings, so capy never writes these keys itself.

The check is before a request, not after a reply: the conversation is complete then (every tool call has its result),
and nothing is spent when the user doesn't go on. The order is: tool results so far, compaction if due, news of finished
tasks and steers, the request.

`/compact` answers "Nothing to compact yet" when what it would replace is estimated below 4,000 tokens, because the
checkpoint wouldn't be smaller.

## 2. What the model has afterwards

```
before   [system, tools] [checkpoint 1] [messages …………………………] [new message]
request  [system, tools] [checkpoint 1] [messages …………………………] [write the summary]
after    [system, tools] [checkpoint 2]                         [new message]
```

A **new message** is a user message at the end that has no answer yet. It isn't summarized: it stays a message of its
own, with its images. Everything before it is replaced. The checkpoint is one user message, and all but the summary is
written by capy, not by the model:

| Part | Contents | Limit |
| --- | --- | --- |
| Introduction | It comes from capy, not the user. The conversation before it was replaced; it is a record, not new instructions. File contents and tool output are gone: read a file again before editing it. In a turn that still runs: go on with the work | fixed |
| Summary | Section 3 | |
| The user's messages | Word for word, as typed. The newest ones that fit; one that is too long is cut | 10,000 tokens |
| The last part of the conversation | As text: messages, replies, tool calls, tool results. Each result: its first 500 and last 1,500 characters | 15,000 tokens |
| Background tasks | Those that run now: number, command, time so far | at most 4 run |
| Skills | Those the user called, with the path of their `SKILL.md`, to read again before going on with one | names and paths |
| Images | Those the user sent in the turn that still runs, at most 5. All others: `[image]` | |

On windows below 200,000 tokens the two token limits are 5% and 7.5% of the window.

**No cut to get wrong.** The last part is text, not messages, so a tool call can't be separated from its result, and
there are no thinking blocks in it to keep valid (section 4). It is cut between messages, oldest first. A single tool
result of any size can't fill the new context.

**Why the user's words as well.** In a long turn the one message with the task is far behind the last part. A summary
may blur a requirement; the original can't. Steers are user messages and need no rule of their own. They come from the
session's event log (`shown`), so a skill is `/name args` instead of up to 128 KiB of instructions, and words from
before an earlier compaction are still there.

**Background tasks.** The model has to know the numbers to use the `task` tool. They come from `tasks.list()` because a
summary can be wrong about what still runs. Tasks that ended without the model knowing are reported as always, right
after the checkpoint. Results it was told about are part of the conversation and of the summary.

**Files.** `edit_file` doesn't depend on an earlier read: it matches `old_string` with the file on disk, and changes
nothing when that fails. So the worst case after a compaction is a failed edit, not a wrong one. `AGENTS.md` and the
skills list are in the system prompt, which stays byte for byte the same.

Rejected:

- *Keep the last messages as real messages* (pi, and Anthropic's keep-tail compaction). It needs a cut at the right
  place, thinking has to be removed from what is kept, and the journal has to say what was changed. As text the same
  words get there.
- *Keep only the summary.* The model then often repeats the step it has just done.
- *Read the last files again and add them* (Claude Code adds five). They can be large and are often not needed; reading
  is one call without approval.
- *Clear old tool results first.* It breaks the prompt cache each time, needs its own rules and records, and only delays
  the summary. The caps on single results stay the first defence.

## 3. The summary

**The thread's own model writes it**, at the same effort. The request is an ordinary one: same system prompt, tools and
messages, and one more user message with the instructions. So nearly all of it comes from the prompt cache, the model
has the right window and a key, and it can read its own earlier thinking. A changed effort or tool list would empty the
cache ([Anthropic](https://platform.claude.com/docs/en/build-with-claude/prompt-caching#what-invalidates-the-cache)).
DeepSeek also caches [by prefix](https://api-docs.deepseek.com/guides/kv_cache/).

Rejected: *a cheaper model.* For 400,000 tokens with a warm cache, Opus 5.5 pays $0.08 for the input; Haiku 5.5 without
a cache pays $0.20, writes a weaker summary, and may need a key the user doesn't have. *Anthropic's
[compaction API](https://platform.claude.com/docs/en/build-with-claude/compaction-on-demand):* it is in beta and only for
Claude, so capy would need the general way as well.

**Instructions.** They ask for text only, without tool calls, under fixed headings: goal; what the user requires and
prefers; decisions and their reasons; done; in progress; next step; problems and open questions; important files; facts
that would be hard to find again. Exact paths, names, commands and errors. No passwords or keys, no repetition of
`AGENTS.md`. At most about 1,500 words. If the conversation starts with a checkpoint, they say to bring that one up to
date: newer facts win, finished work moves, open points stay. `/compact keep the API decisions` adds the user's text as
the thing to pay special attention to.

**Size.** `max_tokens` is 32,000, and 64,000 at effort `xhigh` and `max`, as thinking counts too (Anthropic says
[at least 16,000 and 64,000](https://platform.claude.com/docs/en/build-with-claude/compaction-on-demand#leave-room-for-the-summary)).
Never more than the model's own limit or the room that is left.

**A summary is used only if it is complete.** The reply must end normally and contain at least one of the headings. A
tool call in it never runs. If it called a tool or has no heading, capy asks once more. Cut off, refused or empty again:
it failed.

**When the conversation is too long for that request**, capy sends it as text instead: one user message, no tools, no
thinking, no images, and tool results cut as in section 2. This is also the way when

- the model can't see images and there are some,
- less than 8,000 tokens would be left for the summary.

It aims at 70% of the known window or of the size that was refused, whichever is less. To get there it shortens the
oldest part first: tool results, then tool calls, then whole messages, of which the beginning and the end stay as long
as there is room. An earlier checkpoint always stays in full. If the provider refuses that too, capy tries 50% and 35%,
and then gives up.

A busy or unreachable provider is asked again, as in any request ([retries.md](retries.md)).

## 4. Thinking, and switching models

**No thinking survives a compaction, and everything after it is sent back unchanged.** There is nothing to strip.

| Provider | Rule | With a checkpoint |
| --- | --- | --- |
| Claude | A signed block is tied to everything before it: `system`, `tools`, messages. If that changed, the request [can fail with a 400](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks#outcomes). If the app writes the summary and sends only that and the next instruction, [later thinking is valid](https://platform.claude.com/docs/en/build-with-claude/compaction-thinking-blocks#when-your-code-writes-the-summary) | Exactly that case. New blocks are tied to the checkpoint, which never changes |
| DeepSeek | With tools, the `reasoning_content` of all earlier replies [must be sent back](https://api-docs.deepseek.com/guides/thinking_mode/), or the request fails with a 400 | No earlier replies are left |
| Another model than before | Claude models [can't all read each other's thinking](https://platform.claude.com/docs/en/build-with-claude/preserved-thinking#which-model-switches-keep-reasoning); what they can't read is dropped | The checkpoint is plain text, so any model can go on |

What is lost: the model no longer has the reasoning behind its last few steps. Only Anthropic's own API could keep it,
and only for Claude.

**A problem that is there already.** The system prompt names the model, and MCP tools can appear or change during a
thread. Both change what earlier Claude thinking is tied to, so by the documentation a thread that switches between
Claude models can get a 400 (`bound to a different conversation`). It does: from Haiku 5.5 over Sonnet 5.5 to Fable
5.2, the request to Fable was refused, and the ones to Sonnet and back to Haiku were not (tried on 2026-12-23). It
isn't part of compaction, but it can hit any request. Such a request, also the one for the summary, is sent once more
without the thinking of earlier replies, which Claude allows (step 0).

## 5. The journal

One new record, written when the summary is complete:

```json
{"seq":812,"ts":…,"type":"compaction","turn":31,"trigger":"auto","model":"anthropic/claude-opus-5-5","focus":null,
 "summary":"## Goal …","content":[{"type":"text","text":"[This message is from capy …"}],"keep":0,
 "tokens_before":812400,"tokens_after":38200}
```

- `content` is the checkpoint exactly as the model gets it, with images as references to `blobs/`, like a
  `user_message`. A later capy with another way to build it still sends the same bytes, so the cache and Claude's
  thinking stay valid.
- `summary` is the part people read.
- `keep` is how many new messages (section 2) at the end of the history stay as they are, after the checkpoint.

**Resume.** `rebuild_history` goes through the records as before. At a `compaction` it replaces all but the last `keep`
messages with its `content`. Without one, nothing changes. The same function builds the session's history right after a
compaction, so a live and a resumed thread can't differ.

**Old messages.** The projection goes through all records as before, so a client gets the whole conversation, with
`compacted` at its place.

**Usage.** The requests of a compaction are `usage` records like all others, so totals and cost include them, also when
it was cancelled. `assistant_message` gains `context_tokens`, the size of that request with its reply (section 6).

| Case | What happens |
| --- | --- |
| Cancelled or failed | No record. The history is what it was. Only `usage` and, for `/compact`, the empty turn remain |
| Crash before the record | The same. The turn is closed as `interrupted` on the next open, as today |
| Crash while it is written | The torn line is cut off on the next open, as today |
| Crash after it | The thread is compacted |
| The thread isn't saved | It works, in memory |

**An older capy** (after `capy update --rollback`) skips the record and sends the full history. Tried with a build from
just before 3e70727 and a scripted model: it opens such a thread and sends every message. That may be too long again,
and Claude may refuse thinking from after the compaction. The older version can't be changed and the format number is in
the first record, so capy can't prevent it. `/new` helps. When a newer capy opens the thread again, the compaction
counts again.

## 6. How full the window is

Built-in windows, from the providers' model pages:

| Models | Window | Source |
| --- | --- | --- |
| `claude-fable-5-2`, `claude-opus-5-5`, `claude-sonnet-5-5`, `claude-haiku-5-5` | 1,000,000 | [Models overview](https://platform.claude.com/docs/en/models/overview#all-models) |
| `deepseek-flash`, `deepseek-v4-pro` | 1,000,000 (the page says "1M") | [Models and pricing](https://api-docs.deepseek.com/quick_start/pricing/) |

A `[[models]]` entry replaces a built-in one completely, as today, so it needs its own `context_window`.

**Used** = the last complete request: `input + cache_read + cache_write + output`, plus an estimate for what came after
it (tool results, a new message). The reply counts because the next request contains it, with its thinking. Requests
that failed or were cancelled don't count.

**The estimate** is 0.4 tokens per byte, and 3,000 per image. Claude's current tokenizer gives about
[2.5 characters per token](https://platform.claude.com/docs/en/models/overview); for others this is too high, which only
compacts early. It is used for small parts, and in these cases for everything, until the next reply brings the real
number:

| After | Used is |
| --- | --- |
| a compaction | estimated, with the system prompt and tools |
| a resume | the last `context_tokens` after the last `compaction`; estimated in threads from before this |
| a model switch | the old model's number, marked as an estimate, against the new window |

A switch to a smaller window can put the thread over 80% at once. The next message then compacts first.

**Room for the reply.** Claude accepts a request whose input and `max_tokens` together exceed the window, and
[stops when it is full](https://platform.claude.com/docs/en/build-with-claude/context-windows). DeepSeek limits
[input and output together](https://api-docs.deepseek.com/api/create-chat-completion/), and refuses a request that asks for more
than is left (tried on 2026-12-23). capy asks for 393,216 output tokens, so above about 600,000 tokens of input this
matters. When the window is known, capy sends the smaller of the model's `max_tokens` and `window − used − 2%`, but at
least 8,000: with less room it is better to be told that the conversation is too long. At 80% it is still 180,000
tokens, so nothing needs to be reserved. This doesn't touch the cache.

## 7. In the running turn

The session and the agent each hold a copy of the history today, and the agent's `Step` can only add to it.

**The session's history becomes the only one.** Before each request the agent asks (`Step`), and the answer is the
complete list of messages. The session has folded in everything by then, because the agent's events arrive in order. The
messages are `Arc`s, so this costs no copy of images. Replacing the history then needs no special case. Rejected: *a
"replace" message to the agent*, as two copies would have to be changed in the same way.

**The agent writes the summary**, not the session: a session must keep answering clients. `Step` is answered either with
`Go(messages)` or with `Compact(plan)`. The plan has the prepared requests. The agent runs them, sends usage as always,
and reports `Compacted` with the summary or the error. The session builds the checkpoint, writes the record,
replaces its history and answers the next `Step`. Stopping the agent stops the summary, with the code that Esc uses
today.

**`/compact` is a turn without a user message**: `turn_started` (with `kind: "compact"`), `usage`, `compaction`,
`turn_ended`. So everything that depends on "a turn runs" already works: Esc, `busy`, the background process that stays
alive and doesn't switch versions, a client that attaches later. The same trial showed that it opens a journal with such
a turn, and closes an unfinished one.

| Meanwhile | What happens |
| --- | --- |
| A message is typed (steer or queue) | It waits, and is sent when the compaction is done |
| Esc during `/compact` | The thread is as before. Waiting messages go back to the input box, as with every cancelled turn |
| Esc during an automatic one | The whole turn stops, as Esc always does. The history isn't replaced |
| A background task ends | The model is told with the next request, after the checkpoint |
| A steer arrives | It doesn't interrupt the compaction. It is in the request right after it |

**When an automatic one fails**, the turn goes on without it if the window is less than 95% full, with a notice.
Otherwise the turn ends with an error, as it does when an `overflow` one fails.

## 8. Limits

**No loops.**

- With less than 10% of the window to replace, or 4,000 tokens, an automatic one doesn't start: something else fills the
  window.
- The checkpoint is limited in every part, so it can't be too big because of a long message or tool result. What can be
  too big is what compaction doesn't touch: the system prompt, the tools and the new message.
- If the estimated size after a compaction is still over half of the trigger, automatic compaction stops in this thread
  until the user compacts, switches the model, or the thread is opened again. The user is told once.
- After a failed automatic one, the next try is when the window is 5 points fuller. After three failures in a row it
  stops too. The third notice says so.
- `overflow` compacts once per request. If the retry is also too long, the turn fails.

**Recognising "too long".** `http.rs` gives errors a type instead of only text. Status 413, or 400 and 422 with a known
phrase: "prompt is too long" (Anthropic), "maximum context length" and `context_length_exceeded` (OpenAI-compatible
services). DeepSeek doesn't document its message; it answers 400 with "This model's maximum context length is 1048576
tokens. However, you requested 1150413 tokens (1150008 in the messages, 405 in the completion)" (tried on 2026-12-23).
An unknown phrase is shown as an error, as today.

**A message that is too large by itself** stays in the history without an answer, and would be in the way of every
message after it. So `overflow` only keeps the messages of the running turn, and replaces earlier ones without an
answer. The checkpoint has their beginning.

**When it doesn't help**, the turn ends with one of these instead of raw JSON (which goes to the log):

- `This conversation no longer fits deepseek-flash's context window, and compacting it didn't help. Use /model for a
  model with a larger window, or /new.`
- `Your last message is too large for claude-opus-5-5's context window. Send a shorter one.`
- With `auto = false`: `This conversation no longer fits claude-opus-5-5's context window. Use /compact, or /new.`
- `This conversation is too long for claude-opus-5-5's context window, and compacting it failed: <reason>. Use /compact
  to try again, or /new.`

`turn_ended` gains `reason`: `context_full` for these, and for a reply that was cut off. The TUI shows them in red as they
are, without "request failed:".

**A reply cut off because the window is full.** Claude's `model_context_window_exceeded` is an unknown stop reason to
capy: the turn counts as a success and tool calls run although the last one may be incomplete. Anthropic says to
[treat it as truncated](https://platform.claude.com/docs/en/build-with-claude/handling-stop-reasons). It becomes a
`StopReason` of its own, with the same text in the journal:

- With tool calls: none runs. Each gets a result that says why, as with `max_tokens`, then capy compacts and the model
  goes on.
- With text only: the text stays, and the turn ends as failed: `the reply was cut off: the context window is full`. In
  `capy -p` that means exit code 1. The next message compacts first.

DeepSeek reports `length` for both this and `max_tokens`. That is handled as `max_tokens` today, and the check before
the retry compacts if the window is full.

**Cost.** With Opus 5.5 at 400,000 tokens and a warm cache: $0.08 to read the conversation, about $0.12 for the summary,
and about $0.17 to cache the new context of about 35,000 tokens, system prompt and tools included. Each request after it
costs $0.01 instead of $0.08, so it has paid for itself after about five. With a cold cache (Claude's lasts
[5 minutes](https://platform.claude.com/docs/en/build-with-claude/prompt-caching)) reading costs $2.00, but the next message would
have paid that anyway. At DeepSeek's [peak prices](https://api-docs.deepseek.com/quick_start/pricing/) the same compaction costs
about 2 cents with `deepseek-flash` and 9 cents with `deepseek-v4-pro`; reading 400,000 tokens without a cache costs 12 and 53
cents.

## 9. The TUI

**Running.** On the input box's top border, where "thinking" is: ` ✻ compacting 8s · esc to cancel `. It is visible
wherever the messages are scrolled to, and it is how capy shows time already. A line in the message area would have to
be removed again on Esc. The bottom border says `Enter steer · Tab queue · Esc cancel`.

**Done.** A divider in the messages, across the width. A click opens the summary below it, like a
tool's output, and scrolls until all of it shows, or its beginning if it is higher than the screen:

```
──────────────── ▸ Compacted · 812k → ~38k tokens ────────────────
```

Automatic: `Compacted automatically · …`. The first number is what the last request used, the second is an estimate. The
opened part starts with the focus, if there was one: `Focus: keep the API decisions`.

The last part of the conversation is above the divider, although the model still has it as text. The divider says when
it happened, not what the model has.

**Not done.**

| Case | Text |
| --- | --- |
| Esc during `/compact` | `⚠ Compaction cancelled. Nothing changed.` |
| `/compact` failed | `⚠ Compaction failed: <reason>. Nothing changed.` |
| An automatic one failed, the turn goes on | `⚠ Couldn't compact: <reason>. Going on without it.` |
| The third one in a row | `⚠ Couldn't compact: <reason>. capy won't try again by itself; /compact does.` |
| Automatic compaction stopped | `⚠ Compacting doesn't free enough of the context window any more. /compact tries again; /new starts fresh.` |
| `/compact` with little in the thread | `Nothing to compact yet`, in the palette |
| `/compact` while a reply runs | `Wait until this reply finishes`, in the palette |
| The background process is older | `This thread's background process is an older capy that can't compact. It switches to this version when it is idle` |

**The window.** In front of the token count: ` 41% · 1.2M tokens `. The percentage is how full the window is now. The
count is what the thread has used in total, which grows with every request and never goes down. A click still switches
the second part to cost. Without room for both, only the percentage is shown.

| Fullness | Colour (with `at = 80`) |
| --- | --- |
| below 60% | as now |
| from 60%: within 20 points of the trigger | yellow |
| from 80%: at the trigger | red |

An estimate has a `~` in front. With `auto = false` or automatic compaction stopped, the colours use 80%. An unknown
window shows no percentage, only the count. The card on hover gains a first line: `context 412,000 of 1,000,000 ·
compacts at 80%`, or `context 412,000 · window unknown`. (Since the model's name moved to the input box's border, only
the card says how full the window is, and the colours are gone.)

The percentage isn't a third view of the meter: the view is saved when capy restarts into another version, and an older
version would refuse the file and lose the draft.

`/compact` is in the category "thread", takes arguments and doesn't run during a reply. Choosing it closes the palette
and starts it. Typed text after it (`/compact keep the API decisions`) works like `/model name` does. `/config` shows
the window and trigger.

## 10. Protocol and `capy -p`

All additive, protocol version 1, capability `compact`.

| Method | Params | Result / errors |
| --- | --- | --- |
| `thread.compact` | `focus` (optional) | `{turn}`. Errors: `busy`, `nothing_to_compact`, `upgrading` |

| Event | Durable | Data |
| --- | --- | --- |
| `compaction_started` | no | `trigger`, `tokens_before` |
| `compacted` | yes | `trigger`, `focus`, `summary`, `tokens_before`, `tokens_after` |
| `context` | no | `used`, `estimated`, `window` (or null), `at` (or null: not automatic). After each reply, tool result, compaction and model switch |
| `turn_started` | yes | gains `kind`: `compact` |
| `turn_ended` | yes | gains `reason`: `context_full` (section 8), and `unavailable` ([retries.md](retries.md)) |

The snapshot gains `context`, and the turn in progress in `synced` gains `compacting` (`trigger`, `elapsed_ms`). A
failure in a turn that goes on is a `notice`; otherwise it is in `turn_ended`. A request that is made again after a
refusal keeps its number, and `request_started` comes twice.

A newer TUI with an older process has no `compact` capability: it says so, and shows no percentage. An older TUI with a
newer process skips the events: it shows a turn without a message, and Esc works. `trigger` accepts unknown values.

**`capy -p`** compacts automatically with the same rules. `stream-json` gains
`{"type":"compaction","trigger":"auto","tokens_before":812400,"tokens_after":38200}`; `--verbose` prints a line. The
usage and cost in the result include it. `turns` and `--max-turns` don't, because it isn't a step of the task. There is
no `-p "/compact"`: no built-in command works there.

`capy threads` doesn't change.

## 11. Steps

Each works on its own and can be released.

| | Step | Tests |
| --- | --- | --- |
| 0 | Two existing problems. A full window ends a reply as cut off (section 8). A Claude request refused because of old thinking is sent once more without it | Scripted: no tool runs, `-p` exits 1. The thinking retry with a local HTTP server |
| 1 | One history: `Step` answers with all messages, in `Arc`s. Nothing visible changes | The existing agent, steer and task tests; the same request bodies as before |
| 2 | `/compact`: the summary request, the checkpoint, the record, resume, the method and events, the divider and Esc | Checkpoint: limits, user words, skills, tasks, images, a second compaction. Journal: live and reopened history are equal, a crash at each point, an unknown record in an older version. Session: messages meanwhile, cancel, failure, a tool call instead of a summary. TUI: all texts of section 9, narrow terminals. Real binary: `/compact`, restart, resume |
| 3 | `context_window`, how full it is, the border, a `max_tokens` that fits | Resume, model switch, unknown window, a cancelled request. Colours at their limits |
| 4 | Errors that are "too long": the text form, one retry, clear messages. Also for unknown windows | Known phrases and others. Scripted: refused once, refused always, a message that alone is too long |
| 5 | Automatic compaction, `[compaction]`, `-p` | Before the first request and between tool calls, with a steer and a finished task at the same moment, failure, no loop with a system prompt that is too big |

Step 2 works at any size that still fits, so it doesn't wait for step 4. The scripted model has what this needs: errors
with a status and a text that count as "too long", a window size (`CAPY_TEST_LLM_WINDOW`), and expectations on
`max_tokens` and on a request without tools.

A real check with each provider before the release of step 2, with a key the owner provides: that a Claude and a
DeepSeek thread go on after a compaction with thinking and tools, that the summary request reads from the cache, and
what DeepSeek answers to a request that is too long.

Later, if it is needed: writing the summary ahead of time in the background, as OpenCode does, so that nobody waits.

## 12. What others do

Read on 2026-12-23: Anthropic's documentation and posts, and the code of [pi](https://github.com/earendil-works/pi) at
`ad57f34`, [Codex CLI](https://github.com/openai/codex) at `49f90c0` and
[OpenCode](https://github.com/anomalyco/opencode) at `3bb12c0`. None of it was run. Only ideas are used, no code or
prompt text. pi and OpenCode have the MIT licence, Codex Apache 2.0.

| | Anthropic | pi | Codex CLI (local way) | OpenCode |
| --- | --- | --- | --- | --- |
| Trigger | API: on request, or [at 150,000 tokens][a-threshold] by default | [16,384 tokens left][pi-defaults], checked between steps; `/compact` | [90% of the window][cx-limit]; `/compact` | [15% left, at least 16,000][oc-ceiling]; on request |
| Kept word for word | [What the app keeps after the block][a-tail]. Claude Code: [the five files used last][a-context] | [About 20,000 tokens][pi-defaults] as messages, cut [never at a tool result][pi-cut] | [20,000 tokens of user messages][cx-user], no replies or tool results | [15,000 tokens][oc-doc] as [text in the checkpoint][oc-checkpoint] |
| Summary | [State, next steps, learnings][a-threshold]; decisions and open bugs, [not raw tool output][a-context] | [Goal, constraints, progress, decisions, next steps, context][pi-prompt], and lists of files read and changed | [Progress, decisions, constraints, next steps][cx-prompt] | [Objective, requirements, decisions, work state, next move, files][oc-prompt] |
| Request | The API's own | [New request, conversation as text][pi-doc], no cache | [The normal history and a prompt][cx-loop] | [The normal request and a prompt][oc-doc], to use the cache |
| Again | [The new summary covers the old one][a-again] | [Updates the old summary][pi-update] with what is new | The old summary is in the history that is summarized | [Updates the old checkpoint][oc-prompt] |
| Old tool output | [Separate API feature][a-clear], off by default | Not in the thread; [2,000 characters][pi-clip] in the request | Goes away with the summary | [Removed in version 2][oc-doc]; [1,250 characters][oc-clip] in the kept text |
| Storage and resume | The app stores a signed block | [An entry with the summary and the first kept entry][pi-doc] | [The whole new history][cx-stored] in the session file | [A message with a reference][oc-kept] to what is kept |
| Too long | [An error; compact before it][a-check] | [Compacts and retries once][pi-retry] | The summary request [drops the oldest item and retries][cx-drop]. For a normal request: not confirmed | [Compacts and retries once][oc-doc]; the summary request [shrinks in steps][oc-shrink] |
| The user sees | Claude Code: not looked at | Status with a cancel hint, a line [that opens][pi-line], [percent in yellow above 70 and red above 90][pi-footer] | "Compacting context", then [a line with the time][cx-line] | A line [that opens the summary][oc-line] |

Anthropic also warns that [compaction alone doesn't make long tasks work][a-harness]: progress belongs in git and files.
Its
[memory tool][a-memory] is for that. capy's model has the workspace, git and `AGENTS.md`; notes of its own are another feature.

Where the decisions come from:

| Decision | Follows | Why, or why not |
| --- | --- | --- |
| 80%, set as a percentage | OpenCode and Codex in kind | They wait longer (85%, 90%). 80% leaves small windows room for a tool result and the summary |
| At most 400,000 tokens without `at` | – | What each request costs, see section 1 |
| Check between requests | pi, OpenCode | Codex too, as far as read |
| The thread's model, normal request plus instructions | OpenCode, Codex | The cache. pi's text request is capy's second way, as in OpenCode |
| Fixed headings, updating the old summary | pi, OpenCode | Anthropic: [first make sure that nothing is missing, then shorten][a-context]. The wording has to be tested on real threads |
| The last part as text | OpenCode | Differs from pi and Anthropic: capy switches between Claude and DeepSeek, whose rules for thinking contradict each other |
| The user's words | Codex | Half its amount, as capy also keeps the last part |
| Tasks from capy's own data | [OpenCode][oc-tasks] | Same reason |
| Files named in the summary, no list by capy | OpenCode | pi's list misses what shell commands change, and grows with every compaction |
| The full checkpoint in one record | Codex | pi and OpenCode store a reference, so a new version can change what an old thread sends. That would break the cache and Claude's thinking |
| Too long: one retry, then smaller in steps | pi, OpenCode | OpenCode's steps are 85, 70, 50 and 35%. capy starts at 70%, as its estimate of tokens is rougher |
| Stop when it doesn't help | Own | None of the three was seen to do it for automatic compaction. OpenCode's documentation says that it can't help then |
| `/compact` waits for the reply | Own | pi stops the reply, which loses work. OpenCode waits for a safe point; that can come later |
| Status, a line that opens, a percentage | pi, OpenCode | Codex shows [what is left][cx-left]; capy shows what is used, so that the number grows towards the limit |

[a-threshold]: https://platform.claude.com/docs/en/build-with-claude/compaction-threshold
[a-tail]: https://platform.claude.com/docs/en/build-with-claude/compaction-keep-recent-turns
[a-again]: https://platform.claude.com/docs/en/build-with-claude/compaction-on-demand#compact-again
[a-check]: https://platform.claude.com/docs/en/build-with-claude/compaction-on-demand#check-the-request-before-you-send-it
[a-clear]: https://platform.claude.com/docs/en/build-with-claude/context-editing
[a-memory]: https://platform.claude.com/docs/en/agents-and-tools/tool-use/memory-tool
[a-context]: https://www.anthropic.com/engineering/effective-context-engineering-for-ai-agents
[a-harness]: https://www.anthropic.com/engineering/effective-harnesses-for-long-running-agents
[pi-doc]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/docs/compaction.md
[pi-defaults]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/src/core/compaction/compaction.ts#L126
[pi-cut]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/src/core/compaction/compaction.ts#L791
[pi-prompt]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/src/core/compaction/compaction.ts#L509
[pi-update]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/src/core/compaction/compaction.ts#L542
[pi-clip]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/src/core/compaction/utils.ts#L95
[pi-retry]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/src/core/agent-session.ts#L3294
[pi-line]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/src/modes/interactive/components/compaction-summary-message.ts
[pi-footer]: https://github.com/earendil-works/pi/blob/ad57f345a454ce6934391f5ab11f51280e38eed7/packages/coding-agent/src/modes/interactive/components/footer.ts#L201
[cx-limit]: https://github.com/openai/codex/blob/49f90c0444d93352a54c69bc9c0537495ca58a3c/codex-rs/protocol/src/openai_models.rs#L627
[cx-user]: https://github.com/openai/codex/blob/49f90c0444d93352a54c69bc9c0537495ca58a3c/codex-rs/core/src/compact.rs#L71
[cx-loop]: https://github.com/openai/codex/blob/49f90c0444d93352a54c69bc9c0537495ca58a3c/codex-rs/core/src/compact.rs#L321
[cx-drop]: https://github.com/openai/codex/blob/49f90c0444d93352a54c69bc9c0537495ca58a3c/codex-rs/core/src/compact.rs#L402
[cx-prompt]: https://github.com/openai/codex/blob/49f90c0444d93352a54c69bc9c0537495ca58a3c/codex-rs/prompts/templates/compact/prompt.md
[cx-stored]: https://github.com/openai/codex/blob/49f90c0444d93352a54c69bc9c0537495ca58a3c/codex-rs/history/src/lib.rs#L635
[cx-line]: https://github.com/openai/codex/blob/49f90c0444d93352a54c69bc9c0537495ca58a3c/codex-rs/tui/src/chatwidget/compaction.rs#L43
[cx-left]: https://github.com/openai/codex/blob/49f90c0444d93352a54c69bc9c0537495ca58a3c/codex-rs/tui/src/bottom_pane/footer.rs#L954
[oc-doc]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/services/site/src/docs/content/compaction.mdx
[oc-ceiling]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/packages/core/src/session/compaction.ts#L1229
[oc-prompt]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/packages/core/src/session/compaction.ts#L174
[oc-shrink]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/packages/core/src/session/compaction.ts#L123
[oc-checkpoint]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/packages/core/src/session/runner/to-llm-message.ts#L414
[oc-kept]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/packages/core/src/session/history.ts#L335
[oc-clip]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/packages/core/src/session/recent-text.ts#L6
[oc-tasks]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/packages/core/src/session/compaction-background.ts
[oc-line]: https://github.com/anomalyco/opencode/blob/3bb12c0ce058258acd995d1a7f4e2d404084d248/packages/cli-rs/crates/tui/src/routes/session/messages/compaction.rs

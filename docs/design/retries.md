# When the provider is busy or out of reach

A request that fails for a reason that may pass is sent again by itself. There is one implementation: `src/llm/retry.rs`
has the waits and the words, `src/agent.rs` waits and sends. Threads, sub-agents, summaries (compaction.md) and
`capy -p` all use it.

## 1. What is asked again

| What happened | Line |
| --- | --- |
| 529, `overloaded_error`, another 429 or 5xx whose text says "overloaded", DeepSeek's 503 | Claude is overloaded |
| 429, `rate_limit_error` | Claude's rate limit is reached |
| Another 5xx, `api_error` | Claude had a server error (500) |
| 408, 504, `timeout_error`, a network timeout | Claude took too long to answer |
| No connection: no network, no DNS, nobody listens | Can't reach Claude |
| The connection broke, or was closed, before a reply began | The connection to Claude was lost |

The name is the provider's: Claude, DeepSeek, or `provider` as it is in `config.toml`. The header `x-should-retry`
decides over the status when it is there.

Not asked again, because waiting doesn't help: 400, 401, 402, 403, 404, a conversation that is too long (compaction.md),
a missing key, and a 429 that is about money (`enforced_spend_limit_reached`, `insufficient_quota`).

Only while nothing of the reply has arrived. Half a reply can't be continued, and a second one after it on the screen
would confuse. When a reply breaks off in the middle the turn fails with `request failed: …`; its text stays on the
screen, isn't part of the conversation, and no tool call in it runs.

## 2. How long

Ten more tries, after 2, 5, 10, 20, 40, 60, 90, 120, 180 and 240 seconds, each up to 20% shorter or longer so that not
everybody comes back at once: about 13 minutes in all. Every request has its own ten.

- `retry-after` is respected: the wait is never shorter. If a server wants more than 10 minutes, capy gives up at once
  and says how long it is.
- The wait goes by two clocks. The one that counts the time awake stands still while a laptop sleeps, so the time of
  day counts too: after a sleep that was longer than the wait, the next try comes at once.
- A connection that died during the sleep looks alive. HTTP/2 pings find out after at most 50 seconds, and what follows
  is a lost connection as above.

Then the turn fails with the reason, the number of tries and what the server said last. The user's message is in the
thread, as after every failed turn: "continue" is enough to go on. `turn_ended` has the reason `unavailable`.

## 3. During the wait

A turn that waits is a running turn, so everything works as it does while a tool runs. Esc ends it. What the user sends
with Enter goes with the next try, and what they send with Tab follows after the turn; neither shortens the wait.
Quitting leaves the wait to the background process. An update of that process waits for the end of the turn.

Clients hear of it through the live event `retry` (daemon.md, section 4.4), and one that attaches gets it in `synced`. It
isn't in the journal. Each client counts down by itself. An older client ignores the event: it goes on showing
"waiting", or nothing if it attached during the wait. It shows the error in full if capy gives up.

A sub-agent's row says `waiting: Claude is overloaded`. Its limits go on: 30 minutes, and requests that were answered.

A summary is asked for again in the same way. If capy gives up on one that it started by itself, that counts as a failed
compaction (compaction.md, section 8), and the turn goes on if it still can.

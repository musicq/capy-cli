# Ready for people capy doesn't know

What is missing between "works for its author" and "a stranger installs it, trusts it and keeps it". Written on 29
December 2026 for commit 34a2b33. *Tried* means that I ran the binary with an empty home folder and the scripted model.

The base is there: a sandbox, `/undo`, retries, a background process per thread, signed updates, 1,001 tests that pass.
So this is not a list of large features. It is what goes wrong at the edges, what people look for in the first ten
minutes, and what lets them believe what capy says.

## 1. What I found

| Tried | What happens today | Step |
| --- | --- | --- |
| `kill` the TUI, or close its window (SIGTERM, SIGHUP) | It dies at once and leaves the shell unusable: no echo, the mouse prints garbage, the alternate screen stays | 1 |
| A panic in the TUI | The mouse, paste and keyboard modes stay on. Nothing is written down | 1 |
| `capy < file`, `capy \| cat`, a cron job | A Rust panic with a source path, exit 101 | 1 |
| `kill` a `capy -p` that runs a command (CI does this at a timeout) | The command goes on without capy, and there is no result object | 2 |
| `capy -p "…"` with a stdin that nobody closes | Waits for ever and says nothing | 2 |
| `capy -p` without a key | Fails, and leaves a thread behind | 2 |
| One unknown setting in `config.toml` | The whole file is ignored. So a thread goes to DeepSeek although the file says Claude, and is saved although the file says `persist = false` | 3 |
| First start without a key | Nothing says so until the first message has failed | 4 |
| Only `ANTHROPIC_API_KEY` is set | capy starts with DeepSeek and fails | 4 |
| `capy "fix the test"` | A usage error | 4 |
| `cargo test \| tail -5` with a failing test | Exit code 0, for the user and for the model | 5 |
| The model says that the tests pass | Nothing shows whether they ran | 5 |
| A question while you are in another window | Waits until you look | 6 |
| `read_file` of a picture | "stream did not contain valid UTF-8" | 7 |
| `read_file` of a minified file | Up to 4 million characters. A line over 2,000 characters is cut without a word | 7 |
| Naming a file, or writing a long message | By hand, in five lines | 8 |
| "Which keys are there?" | No page says it | 8 |
| `edit_file` with several lines in a file with CRLF | Not found | 10 |

**Compared with [Amp][amp-keys].** Taken over, because people who switch reach for them: `@` for files, Ctrl+G for the
editor, a word when it is done, instructions of your own for all projects, completions for the shell, and a report for
bugs. Different on purpose: Amp's threads live on its server and can be shared; capy's stay on your disk. Amp sends a
bug report with the thread's data to its team; capy prints one without your data and you decide.

## 2. Steps

Each is one or a few commits that work on their own. The order is by what hurts most.

| Step | What |
| --- | --- |
| 1 | The terminal is always given back |
| 2 | `capy -p` ends well however it ends |
| 3 | A mistake in the config |
| 4 | The first start |
| 5 | What really changed: the line after a turn, and `/diff` |
| 6 | capy calls you |
| 7 | Pictures, large files, long threads |
| 8 | The input box: `@`, Ctrl+G, `!`, and `/help` |
| 9 | Your own instructions, completions, `capy doctor` |
| 10 | Small faults |
| 11 | Sub-agents in `capy -p` (subagents.md, step 4) |
| 12 | The project: CI on macOS, known holes in dependencies, a changelog, a README for strangers |

What must not get worse: the window is there in under 0.1 s, a background process takes 6 to 8 MB, and about 3,300
tokens go out before the user's first word.

## 3. The terminal is always given back

One place turns the terminal's modes on and off (`src/ui/screen.rs`): raw mode, the alternate screen, keyboard flags,
mouse, paste, focus (section 8) and the pointer's shape. Turning off is one function that needs nothing from the App,
works twice, and runs on every way out.

| Way out | What happens |
| --- | --- |
| Quit, an error | As today |
| SIGTERM, SIGHUP, SIGINT from outside | Leaves as Ctrl+C does, without a question, and exits with 128 + the signal. The thread goes on in its background process. One without a background process has its turn interrupted first, as after a crash |
| A second signal, or 6 seconds after the first | Ends at once: the terminal, then the commands and MCP servers, then exit. Not a second SIGHUP: a window that is closed sends it twice, once the kernel and once the shell. Not the same signal within 0.2 seconds either: GNU `timeout` sends it to the process and to its group |
| Panic in the main thread | The terminal first, then the message below. Exit 101, also when cleaning up panics again or takes over 5 seconds |
| Panic in another thread or task | The screen stays as it is. The report is written, and a toast names it |
| SIGTSTP from outside (`kill -TSTP`) | The terminal is given back and capy suspends itself. `fg` draws everything again. No key does this (section 14) |

```
capy crashed. This is a mistake in capy. Your thread is saved.
What happened:             ~/.capy/logs/crash-20261229-211530.txt
To continue this thread:   capy -r 01a2c1f41a8a
```

The report has the version, the system, the terminal (`TERM` and the program's name, no other variable), the time in
UTC as in its name, the panic's message and place, and a backtrace. A panic's message can quote a piece of text, so the
file has mode 0600, stays here, and its first line says to read it before sending it to anybody. The newest ten are
kept.

Without a terminal on stdin or stdout: `capy: the TUI needs a terminal. For scripts there is capy -p`, exit 2.

Tests: in a pseudo-terminal, for each row, that the modes are off and `stty` is as before; that the thread goes on; the
file's mode; that a second signal doesn't hang.

## 4. `capy -p` ends well however it ends

- SIGTERM and SIGHUP do what Ctrl+C does: the turn is cancelled, commands are killed, `json` and `stream-json` still end
  with the result object. The exit code is 143 or 129. A second signal ends it at once, after killing the commands and
  MCP servers, and so do 6 seconds after the first; what counts as a second one is in section 3. In another process's
  thread, the turn there is cancelled and the process stays. With `nohup`, SIGHUP does nothing. Until stdin was read, a
  signal just ends the process: nothing has started yet.
- With a prompt given and a stdin that is still open after 2 seconds, stderr says once:
  `capy: waiting for stdin to end; without input for the prompt use < /dev/null`.
- A missing key is found before the thread is made, or before one that is continued gets the message. Still exit 1 with
  the result object, as documented, and with `--detach` too. In another process's thread, that process says whether it
  has the key. For Claude the `ant` login may work without one, so there the request finds out.

## 5. A mistake in the config

| Mistake | TUI | `capy -p` |
| --- | --- | --- |
| A setting or section that capy doesn't know | A warning with its name and line. Everything else counts | The same, on stderr |
| Not TOML, a wrong type, a value that isn't allowed, a file that can't be read | Doesn't start: `capy: ~/.capy/config.toml, line 12: [compaction] at is a percentage from 10 to 95`. Exit 2 | The same |
| `model` or `effort` names one that doesn't exist | A warning, and the default, as today | Exit 2 |

Not starting is new. Until now capy took the defaults for the whole file, so that nothing could keep it from starting.
But the defaults are another provider, another key and saved threads: with a typo, a conversation went where its owner
had said that it shouldn't. Git, Cargo and Codex stop too. An unknown setting is different, because it is mostly one
from a newer or an older capy, and [Cargo][cargo-unused] warns about it as well.

`capy threads`, `update`, `doctor` and `--help` work with any file. So does a TUI that restarts after `/update`, and a
background process that becomes its next version: they say it and go on with the defaults, because stopping would lose
work.

With the defaults instead of a file that can't be used, nothing is deleted or newly saved: `keep_days` and `persist` may
be what the file wanted to say. A thread that is already saved goes on being saved. New versions aren't fetched in the
background either, and `capy threads prune` removes nothing.

An MCP server with a wrong value is a warning as before, and only that server doesn't start: nothing goes to a wrong
place by that. A mistake in `[update]` does stop the start, because a mistyped `off` would turn updates on.

The names of settings are printed, their values never: one can be a key.

## 6. The first start

**The model.** Without `model` in the config it is the first of these with a key: `deepseek/deepseek-flash`, as today,
then `anthropic/claude-opus-5-6`. With neither it stays DeepSeek.

**Without a key** the start screen says it, before anybody has typed:

```
capy needs a key for a model. Set one of these, then start capy again:

  export DEEPSEEK_API_KEY=…     from platform.deepseek.com/api_keys
  export ANTHROPIC_API_KEY=…    from platform.claude.com/settings/keys

A key can also be in ~/.capy/config.toml. /config shows what capy found.
```

It goes when a model with a key is chosen. A message sent anyway fails with the same help instead of the names of
variables alone. The thread's background process ends two seconds after its last window then: it would never see the key
that the user sets now. For Claude, `ant auth login` is named too if `ant` is installed; whether it is signed in is only
known after asking it, and that is slow, so nothing claims that a key is missing then.

**`capy "fix the failing test"`** opens the TUI and sends that. Also with `-c` and `-r`; `-r` without an id shows the
threads first, and the chosen one gets it. `-m` and `--effort` count for it as they do for `-p`, without being saved. One
word without a space is no message: `capy thread` is a typing mistake, and would cost money. It says `capy: no command
"thread". Did you mean "capy threads"? To send it as a message: capy -- thread`. Only an ASCII word, because a sentence
in Chinese or Japanese has no spaces. And only where a command could stand: none can follow `-c` or `-r`, so
`capy -c continue` and `capy -r 0193 continue` are sent.

## 7. What really changed

After a turn that changed files there is one line, and `/diff` opens the changes:

```
3 files changed  +42 −7 · after the last change: cargo test ✓ · /diff
1 file changed  +3 −1 · after the last change: no test or build ran · /diff
```

In a narrow window it stays one line: `, and changed files itself` (below) goes first, then `/diff`, then `after the
last change:` becomes `then`, then the check goes, then the numbers.

**The files** come from the steps that `/undo` records, so they include what commands changed. For each file it is the
state before the turn's first step against the state after its last. What the user or git changed doesn't count, also
when it happened between two steps. A file without a copy (over 10 MB) or that isn't text counts as a file without
numbers. Ignored files that a command changed don't count: that is what builds leave. If something couldn't be recorded
the line starts with `at least`. Counting happens where the steps are recorded. When it takes longer than a second the
turn ends without the line.

**The check** is the last command after the last change that looks like one: a word in it is `test`, `check`, `build`,
`lint`, `clippy`, `tsc`, `pytest`, `vet`, `verify` and the like, and its program isn't one that only looks or moves
things (`cat`, `grep`, `git`, `echo`, …). ✗ when it failed, or the command that it is in. One that still runs in the
background is `running`. A wrong guess here is an omission, never a ✓ that isn't true. So ✓ needs an exit code 0 that
bash can't give when the check failed. After `cargo test; ls`, or `cargo test | head -5`, the line says `cargo test,
result unknown`.

**A check that changes files itself** counts too. Most do in a project that doesn't ignore what tests leave: caches,
reports, `__pycache__`. New files say nothing about the check. But when it changed or removed files that were there
before it (a snapshot, a formatter in the same command), what it said may be about those as they were. Then the line
says `cargo test ✓, and changed files itself`. A cache that is written again counts as that too: capy can't tell it from
a source. What another command changes after the check ends it, as any change does. What a check in the background
changes isn't seen: it can't be told from what the user does meanwhile.

**A pipe hides a failure.** `cargo test | tail -5` ends with 0. Bash knows the status of every part, so capy asks for it
when the command ends. A part that failed makes the check ✗, and the model reads
`exit code 0, but cargo test in this pipe ended with 101`. SIGPIPE (141) in a part that isn't the last is no failure:
that is `head` having enough. Nor is 1 from `grep`, `diff`, `cmp` or `test`: that is an answer. The exit code itself
stays what it is.

Bash says it through a trap (`EXIT`) in front of the command, on its first line, into a pipe of its own. It is there only
for a command that ends with a pipe and has nothing that capy can't take apart (`if`, loops, heredocs, functions, a trap of
its own, `set -v`): a mistake in the first line would show the trap in bash's message. So the command does what it did
without. Tried with 4,000 random commands, with bash 3.2 and 5.2.

**`/diff`** shows the changes since before the last turn that changed something, file by file, as they are now, with
three lines around each. `/diff all` goes back to the start of the thread. It is made when asked for, from the copies
that `/undo` has and the files on the disk, like `git diff`. The page opens during a reply too. A file over 2,000
changed lines is only named.

It is about the files that capy changed since then, and shows all that is different in them: the user's own changes to
these files too, as `git diff` would. A file that is again what it was isn't there. Nor is one that only git changed. A
file without lines says why: not text, too large, no copy. All lines together are at most 1 MB and 20,000, and comparing takes at
most 5 seconds: what doesn't fit is only named. The background process makes it on a thread of its own when a client
asks (`diff.get`, capability `diff`), so neither the reply nor the recording waits for it. Commands whose changes weren't
recorded are counted at the end, with the reason.

The numbers and the check are made once, at the end of the turn, and are in the journal (`turn_ended`, optional field
`changes`), so that a thread that is opened again shows the same. `capy -p` has them in the result object, and with
`--verbose` on stderr.

## 8. capy calls you

| When | Title | Notification |
| --- | --- | --- |
| Nothing runs | `capy · api-server` | |
| A turn runs | `working · api-server` | |
| capy asks something | `needs you · api-server` | `api-server needs you: git push origin main` |
| A turn is over, after 10 seconds or more | `capy · api-server` | `api-server: done`, or `api-server: failed` |

Only while the terminal says that its window or tab isn't in front (focus reports, mode 1004). One that doesn't say it
counts as in front; tmux says it only with `focus-events on`. The state stands first because tabs cut off the end. The old
title comes back when capy leaves.

The notification is OSC 9 where that is known to work: [iTerm2][osc9-iterm], [Ghostty][osc9-ghostty],
[WezTerm][osc9-wezterm] and [kitty][osc9-kitty], known by `TERM` (`xterm-kitty`, `xterm-ghostty`, the only one that ssh
passes on), else by `TERM_PROGRAM`, else by `KITTY_WINDOW_ID` or `WEZTERM_PANE`. Everywhere else it is a bell, also in tmux,
screen and Zellij: that marks the tab. Codex has [the same list][osc9-codex] and Warp, whose own documentation doesn't say
it. A text that starts with a number and a semicolon is something else in iTerm2, Ghostty and kitty: `4;` is a progress
bar. So the text of a project whose name starts with a digit begins with `capy · `.

A question is told at once, with the first line of what the panel asks, 100 characters at most. The end of a turn is
told a second later, if no other turn has started by then: a message that waited, or the report of a task. Turns that
follow each other like that count as one, from the start of the first. The length is what decides, not whether somebody
was away all the time: 10 seconds are easier to explain. Nothing is told of a turn that the user cancelled, nor of what happened before this window
was attached: a question that was open already is only in the title.

```toml
[tui]
notify = "unfocused"   # or "always", "off"
title = true
```

The old title is kept on the terminal's own stack (`CSI 22;2t`, `CSI 23;2t`), as [Vim][vim-title] does. Codex empties the
title instead. A few terminals read these two and have no stack, WezTerm for one, and there the last title stays until
the shell sets another. So the last one is the folder's name, which is never wrong, like Vim's `titleold`. The project's
name is that of its folder, for a git repository its top one, and `~` for the home folder.

Control characters are taken out of everything that goes into these sequences: a branch or a command can contain some.
So are the characters that turn the direction of writing around.

## 9. Pictures, large files, long threads

- `read_file` opens PNG and JPEG, by content and not by name, made smaller like pasted ones. The text beside it says
  `shot.png: PNG, 1440×900`, and `, made smaller to 1568×980` when that is so, for a model that measures in it. The row
  says `read_file  shot.png  · 1440×900`. A model that can't see gets an error that says so. A picture that is in the
  conversation when the user switches to such a model becomes a note, as one from an MCP server does; it doesn't stop
  the next message like a pasted one, which is part of what the user asked. A file over 50 MB or a picture over 50
  megapixels isn't opened, pasted or read: 50,000 × 50,000 pixels of one colour are a small file and 10 GB in memory.
- Another file that isn't text is named as what it is, instead of the UTF-8 error: `cannot read data.bin: it isn't a
  text file (2.1 MB)`. PDF, GIF, WebP and text in UTF-16 are known by their first bytes. Text in Latin-1 can't be told
  from other old encodings, so capy says which line isn't UTF-8 and how to convert the file if it is Latin-1.
- One call returns at most 30,000 characters, in whole lines, and says with which `offset` to go on:
  `... (showing lines 1-812 of 5000; use offset=813 to read more)`. A line over 2,000 characters is cut and says so:
  `… [line cut: 2,000 of 48,211 characters]`. The file goes through in pieces, so its size costs no memory. After what
  is returned, capy reads on for 16 MB at most to count; when that isn't the end, the number of lines is left out.
- Without `at` in the config, capy compacts at 80% of the window, but not later than 400,000 tokens. Who sets `at` gets
  exactly that. An 800,000-token thread costs twice as much per request, and answers don't get better there. Clients
  get the mark in percent, rounded down. `/config` says `at 400,000 tokens, or 80% of a smaller window`.

## 10. The input box

**`@`** at the start or after a blank lists the project's files that git doesn't ignore, with the filter and keys of the
command list. Tab or Enter puts the path in; one with blanks is in quotes. The model gets what is typed: it reads the
file itself if it needs it. Files are found in the background when an `@` is typed, 50,000 at most.

- Only typing opens the list. The arrow keys can go through a message with an `@` in it, and Enter sends a pasted one.
- The message stays on the screen below the list: what is typed after the `@` is a part of it, not only a filter.
- A name that begins with what is typed comes first, then a word in the name, the rest of the name, and the same for the
  folder; then paths that have all the letters in this order. Shorter ones first. With nothing typed: what capy read or
  changed last in this thread, then the top of the project. With 50,000 files a key takes at most 3 ms.
- In the home folder, or one above it, only the files directly in it: the rest is no project, and macOS would ask whether
  capy may look into the user's pictures.
- A picture is attached, as a pasted one is.
- *Rejected: a sentence about `@path` in the system prompt.* The path is in the message as it is. The sentence would cost
  each running thread its cache once.

**Ctrl+G** opens the message in `$VISUAL`, `$EDITOR` or `vi`. The terminal is given back meanwhile (section 3), and what
was saved is in the box afterwards. An editor that fails changes nothing.

- The file is `message.md` in a folder of its own that only this user can open. The folder goes when the editor ends.
- `[image 1]` stays what it is. An image whose placeholder is still there afterwards is still attached.
- The editor runs in capy's process group, as it would under a shell. Ctrl+C is the editor's alone. Ctrl+Z suspends both.
- The shell that reads `$VISUAL` becomes the editor. The one of Debian and Ubuntu would otherwise end by a Ctrl+C that
  was meant for the editor, and what was written would count as nothing.
- The reply goes on meanwhile. What is typed and not read by the editor is dropped, so that it never lands in the box.
- One newline at the end is cut: editors add it. Ctrl+Z in the box brings back the text from before.

**`!`** at the start runs the rest as a command and puts it and its output into the thread, for the next message. It is
the user's own command, so it runs without the sandbox and without a question, and `/undo` doesn't take back what it
did. Only between turns. No request is made.

- A `!` typed at the start of the text turns the box into a command line, with a green border and a green `!` in front.
  Backspace at the start, or Esc, turns it back, and the text stays. Pasted text stays a message, whatever it begins
  with. A message that begins with `!` needs a blank in front. In a command line there is no `/` or `@` list, and
  nothing is attached. Arrow up brings a command back with its `!`.
- `bash -c`, as for the model's commands, in the workspace root, and not the user's `$SHELL`: what the model reads must
  mean what it would mean in its own. Without a terminal and without a time limit. Esc or Ctrl+C stops it.
- Its row is like that of a bash call, but with the output open, at its end, and it is never folded away with others.
- Enter during a reply says that the command has to wait, and the line stays. While a command runs, a message, another
  command, `/undo` and `/update` have to wait in the same way. Nothing queues.
- `/undo` treats a file that the command changed as any other that the user changed: it stays, and is named.
- When capy is closed while one runs, it is stopped, and what it printed until then is kept.
- The TUI runs it, not the background process. It has the environment of the user's terminal, and no other program can
  ask the background process to run something outside the sandbox. That one only gets the result: `thread.command` with
  `id`, `command`, `output`, `exit_code` and `ended` (what happened when there is no exit code), capability `command`.
  It keeps the last 30,000 characters. The same `id` again changes nothing.
- The journal gets a `user_command` record, and clients the event of the same name. It belongs to no turn, so `/undo`
  leaves it. The model hears of it with the next request, in a `user_message` of capy's with the ids in `commands`. When
  that message is taken back, the model is told again with the next one. An older capy skips the record and shows the
  message as a line of capy's, so its conversation is complete too.
- `thread.command` also works during a turn. The TUI starts none then, but a background task that ends, or another
  window, can start a turn while the command runs, and its output must not be lost.
- A thread that has only commands is saved, with `! command` as its title until there is a message. *Rejected: waiting
  for the first message*, as with what `/allow` opens: the output of a long command is worth more, and a client that
  attaches again would not see it.

**`/help`** is a page with the keys and the commands. The start screen names it.

- The keys are one table in the code, for the page and for README.md, and a test compares the two. Then the commands that
  `/` lists, and what `/`, `@` and `!` do. The page also opens during a reply.
- The start screen shows `/help all keys` last. Where that doesn't fit, `/model` loses its words first and goes next.
- `?` alone isn't bound: it is the first character of a message.

## 11. Your own instructions, completions, a report

- `~/.capy/AGENTS.md` comes before the project's files, for what you want everywhere. Those of the project win. It is
  read when they are and has a share of the same 32 KiB, the last one: what a repository says about itself matters more
  there. `/config` names all the files that the thread has. The start screen doesn't: it names none today.
- `capy completions bash|zsh|fish` prints the script for the shell, without hidden commands and flags. The message isn't in
  it: zsh would offer files where the commands belong.
- `capy doctor` checks what capy needs and prints it, ready for a bug report: version, system, terminal, home folder and
  its rights, config and its mistakes, for each provider whether there is a key and from where, the sandbox, git, MCP
  servers by name, background processes, the last crash. No keys, no values, no text of threads, and no network. Paths
  start with `~`. Exit 1 if something is broken.
  - A line starts with `✓`, `!` (it works, but look at it) or `✗`. No key is `✗` only for the model that capy starts with.
  - It shows providers for which there is a key, and those that the config adds. While the config can't be used, neither
    the model nor the keys are shown: they would be the defaults', not the user's.
  - Whether a background process answers is asked with a connection that says nothing: any version lets go of it, and to
    the process it was no client. Whether a folder can be written is asked of the system, not tried.
  - Every program gets 2 seconds and is ended with all it started. Apple's `git` opens a window when Apple's tools aren't
    installed, so `xcode-select -p` is asked first.
  - On Linux the sandbox is tried without the rules for the folder: for those capy makes folders.

## 12. Small faults

- `edit_file` finds several lines in a file with CRLF, and writes the file's own line ends. In a file with both, the
  lines that are replaced decide. A `\r` that the model writes is taken as it is: that is how it can change line ends.
- `write_file` over a file whose lines all end with CRLF writes CRLF too, unless the new text has a `\r` of its own.
- `529 <unknown status code>` loses the second part, also where the web tools and the updater name a status.
- A photo is turned upright, as its EXIF data says: a service may not look at that, and a photo that is made smaller has
  none any more. The text of `read_file` then says `turned upright to 1176×1568`, or `turned upright and made smaller to
  …`. A small one is encoded again for that, at a quality that shows no difference. One without the mark keeps its bytes.
- After a picture a process stays large on macOS, whose allocator keeps the freed blocks: 77 MB resident after one
  screenshot instead of 8. capy asks it to give them back. 19 MB are left then, with the picture, which is part of the
  conversation. (Activity Monitor's number goes from 20 to 6 MB.)
- One program starts at a time (`src/start.rs`). On macOS a pipe is made in one call and closed for other programs in the
  next, so one that started in between held it, and whoever read to its end waited for that program. MCP servers too:
  `rmcp` makes their pipes and starts them in one call.
- Tests in `src/ui/history.rs` leave folders behind. So do those that end capy with SIGKILL: `/tmp/capy-t-…`, which a
  process removes when it ends, and sometimes the test's own home, in which a dying process still writes.

## 13. The project

CI runs the tests on macOS too: that is where most people will use capy, and the sandbox there is another one. A job
looks for known holes in the dependencies ([RustSec][rustsec]), also once a week. `CHANGELOG.md` starts. The README says
in one screen what capy is, how to install it, the first task, and what it can reach. `AGENTS.md` has what an agent or a
newcomer needs to work on capy itself.

**Only the owner can do these:** choose a license (without one nobody may use the code), make the signing key and the
`release` environment (release.md), push the first tag, and turn on private vulnerability reports.

## 14. Left out

- **Keys typed into capy.** A login page has to keep the key somewhere. A variable or the config file is enough, and
  says where it is.
- **Asking whether to trust a folder.** A project's `AGENTS.md` can't approve anything, and commands run in the sandbox.
- **A limit in dollars.** Useful, but it belongs to work without anybody there (`/until`), which comes later.
- **`/btw`, one page for all threads, sub-agents that write.** Good ideas with a design of their own. None of them keeps
  a stranger from using capy.
- **Telemetry, reports that send themselves.** What capy knows stays on the disk.
- **Key bindings in the config, vim keys, themes.** Ctrl+G opens the real editor.
- **A key that suspends capy.** Elsewhere that is Ctrl+Z, but here it undoes in the input box. It was chosen for that on
  purpose, and a new habit must not take it away.

[amp-keys]: https://ampcode.com/docs/cli/keybindings
[cargo-unused]: https://doc.rust-lang.org/nightly/nightly-rustc/src/cargo/util/toml/mod.rs.html
[osc9-iterm]: https://iterm2.com/documentation-escape-codes.html
[osc9-ghostty]: https://ghostty.org/docs/vt/osc/9
[osc9-wezterm]: https://wezterm.org/escape-sequences.html
[osc9-kitty]: https://sw.kovidgoyal.net/kitty/desktop-notifications/
[osc9-codex]: https://github.com/openai/codex/blob/main/codex-rs/tui/src/terminal_capabilities.rs
[vim-title]: https://vimhelp.org/term.txt.html#t_ST
[rustsec]: https://rustsec.org/

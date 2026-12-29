# Taking back what capy did

Goal: one command takes back the last message and what capy did to the files because of it. What the user wrote stays,
and capy says what it can't take back and what it can't tell apart.

capy writes without asking, except for a list of risky actions. This is the other half of that choice. Steps 1 to
3 of section 12 are built. What is called "tried" was tried on 2026-12-25 with a small model of the rules, before there
was product code (section 11).

## 1. What it is for

```
> /undo

╭ Take back ───────────────────────────────────────────────────────────────╮
│ ◆ "make the parser faster" and what came after it                        │
│                                                                          │
│   stays       README.md           you changed it too                     │
│   goes away   src/simd.rs         new                                    │
│   goes back   src/parser.rs                                              │
│   goes back   Cargo.toml          changed while `cargo add memchr` ran   │
│                                                                          │
│   Can't be taken back: `git push origin main`                            │
│   Not checked: ignored folders, other folders, databases, the network    │
╰ Enter take back · Esc leave ─────────────────────────────────────────────╯
```

Then the files are as they were, the message is in the input box to be changed and sent again, and the model doesn't
know that it was ever said. `/redo` puts everything back, until the next message is sent.

| Question | First version | Later |
| --- | --- | --- |
| What | The user's last message, everything after it in the thread, and the files that capy changed since | |
| Going back further | `/undo` again takes back the message before it | `↑` in the panel (step 4) |
| Only the files, or only the messages | No. When there is nothing to do for the files, it is only the messages | `Tab` in the panel (step 5) |
| Undoing the undo | `/redo`, until the next message is sent | |
| Asks first | Always | |

- **"Since the message" is the whole turn, and turns that capy started itself** after it, because a task or a sub-agent
  had ended. A `/compact` after the message goes too.
- **Steers belong to the turn they went into.** All messages of the turn come back into the input box in their order,
  with their images, as messages that weren't sent do today. A `/skill` comes back as it was typed.
- *Rejected: going back to a steer in the middle of a turn.* Claude Code [can't do it either][cc]. It would need a rule
  for half a turn, for something the user can say in the box.
- *Rejected: no question.* The list is where the user sees that a file is wrongly counted as capy's. That can happen
  (section 2).

## 2. The rule: what is the user's stays

capy doesn't compare "before the turn" with "after the turn". It records each **step**: one call of `edit_file` or
`write_file`, or one command, with the state of the files right before and right after it. What changes between two
steps, or after the last one, isn't capy's.

At `/undo`, for every file that a step changed since the message:

| The file | What happens |
| --- | --- |
| Is as capy's last step left it, and each step began where the one before ended | It goes back to the state before capy's first step. A new file goes away, a deleted one comes back |
| Was changed by somebody else between the steps or after them | It **stays** as it is, whole, and the panel says so |
| Is already as it was before | Nothing |

An edit by hand *before* capy came to the file is part of what it goes back to, so that stays too.

**Then one more check: nothing that isn't capy's may vanish.** The rule alone isn't enough. The user edits `a.rs`, capy
renames it to `b.rs`: `a.rs` stays (it is gone), `b.rs` is "capy's new file" and would go away with the user's text. So
capy collects the text that isn't its own, line by line: what a file held before capy's first step, and what came in
between steps. If a line of it is on the disk now and would be nowhere afterwards, the file that has it stays.

**And what a command only read?** capy runs `cp notes.md old/`, and the user deletes `notes.md` then. The copy is
capy's new file and the last place of their text, but the step knows nothing of `notes.md`. So the step keeps the name
of the tree of all files before it, and at `/undo` capy compares that with the folder: what was in a file that is gone
or different by now counts as the user's text too. If that can't be found out, every file stays that has text which
would be nowhere else. This needs one more look at the folder, and only when a file of a command's goes. For text that
the *model* read and wrote again with `write_file` capy has no such trace: it counts as capy's.

This was found by trying: in 398,530 random threads the rule without the check lost a line of the user's in 14,897, and
with the check in none.

**The one gap: an edit while a command runs.** When a file changes during `cargo test`, nobody can tell who did it. It
counts as the command's, because that is what `/undo` is for. In trials where the user typed during every second
command, 14 of 25 undos took a line of theirs along. Three things keep it from being a loss: the panel names the command
that ran, the state from before the undo is recorded first, and `/redo` brings it back (25 of 25). If the user gets rid
of `/redo` by sending the next message, the text is still in the record for 7 days, but no command shows it.

- *Rejected: before and after the turn*, as most do it. A turn takes minutes, and people edit meanwhile. In the same
  trials with real files this lost text in 131 of 175 threads; putting the whole folder back, in 153.
- *Rejected for now: merging*, so that capy's lines go and the user's stay in one file. Tried: 56 of 125 files merged
  without a conflict, and in 9 of those lines of capy's were left. The result can be code that nobody wrote. It is worth
  another look when "stays" turns out to be frequent (step 6).
- *Rejected: asking for each file.* The list and `/redo` are quicker.

**Files are only put back one by one.** capy writes nothing that isn't on the list, never goes through a link into
another folder, writes a new file and renames it, and keeps the rights of a file that is there. Directly before that it
looks again: if something changed since the question, it asks again.

- A new file changes places with the old one in one step of the file system, and then capy looks what it got. If
  somebody saved the file in that very moment, they are changed back. Where a file system can't do that, a moment
  remains.
- A file that a command brought from another folder (`mv ../notes.md .`) is older than the command, and its text is
  nowhere else. It stays: `it is older than the command`. Also when the command changed it as well, which its time of
  birth tells. But `mv` from another disk makes a copy, and with bubblewrap each folder opened with `/allow` is like
  one. If the command also changed that copy, it looks new and goes with the undo. `/redo` brings it back.
- What the user saves right after a command, while capy still looks at the folder, isn't the command's: the time of the
  last change, which programs can't set, lies after its end. When a later command deletes that file, there is nothing
  that is surely the user's to bring back, but the panel names it.
- Not kept: hard links (a file that goes back is a file of its own) and extended attributes.

## 3. What can't be taken back

| What | What capy does |
| --- | --- |
| Commands that the user approved (push, publish, delete a branch) | Lists them. The journal has them with their reason |
| A commit that capy made | It stays, the files go back. The panel says `1 commit stays: 3f2a9c1`. What was staged stays staged |
| capy switched the branch, pulled, merged or rebased | Files that git itself moved from the old commit to the new one stay with the branch. Edits come back, also uncommitted ones that a `git reset --hard` swept away |
| Ignored files that a command changed | They stay. A file such as `.env` is named when its size or time changed. In an ignored folder (`target`, `node_modules`) nothing is looked at |
| A file that git ignored until this command, as the command changed `.gitignore` | It stays when it changed: `git ignored it, so capy has no copy`. It was there before, so it must not look like a new file |
| Settings in `.git/config`, and git's own state | They stay. Hooks go back (section 9) |
| Other folders, databases, containers, the network, MCP tools | Not seen. When a command or an MCP tool ran, the panel has the line `Not checked: …` |
| Files over 10 MB, unreadable ones, sockets | They stay, and are named when they changed |
| Money | The cost stays (section 6) |

`edit_file` and `write_file` know their file. So what *they* changed is recorded everywhere, also in `.env` and in
another folder.

- *Rejected: recording ignored files such as `.env` before each command.* It would copy secrets into `~/.capy` that no
  tool has touched. The name is enough to know where to look.

## 4. The record

One git store for each thread, in `threads/<id>/undo/`: a git folder of its own, with its own index. Not the project's
`.git` with another index, as the first trial for the roadmap did it. That turned out to be wrong:

| Tried | The project's `.git`, other index | A git folder of its own |
| --- | --- | --- |
| Windows line ends, git-lfs, `$Id$`, UTF-16 | Other bytes than on the disk: git converts them. A git-lfs file would come back as its pointer | The same bytes (`info/attributes` switches all conversion off) |
| The project's `.git` | A filter wrote into it | No content changed. Git renews the time of an object that it finds there |
| A command in the project's git config (`core.fsmonitor`) | Runs, outside any sandbox | Doesn't run |

- **Objects of the project are used, not copied** (a variable for the calls that need them, no file). That makes a
  record small. The price: a `git gc --prune=now` in the project can remove a version that was only staged. So the
  version from before a command is copied at its end, for each file that it changed, and before the question capy checks
  that every version is there. If one is gone, the file stays, and the panel says why.
- **A head start.** Hashing 65,730 files takes 15 s. A copy of the project's index saves that, but it has the converted
  versions. So files whose size differs from the object's, or that have a filter or an encoding, are hashed again.
  Tried: 1.7 s, and the right bytes in all of the cases above. A split or sparse index isn't used.
- **What is recorded:** everything that git wouldn't ignore, and what the project tracks although it is ignored. The
  whole repository, also when capy was started in a folder below. `.git/info/exclude` and the user's own ignore file
  count.

- **Contents that file tools changed** are in `undo/files/`, by git's name for them, so that this needs no git at all.

**When.** Before a command, and after it. "Before" makes the command wait; "after" runs while the model thinks, and only
the next command waits for it. The first record begins with the first message, beside the first request. For a file tool
only its one file is recorded.

| Time and disk (Intel Mac, 16 threads) | First | Nothing changed | 5 files changed | Store |
| --- | --- | --- | --- | --- |
| 5,000 files, git | 0.4 s | 33 ms | 64 ms | 0.5 MB |
| 5,000 files of 4 KB, no git | 4.3 s | 33 ms | 62 ms | 20 MB |
| 65,730 files (rust-lang/rust) | 1.7 s | 0.5 s | 0.6 s, 200 files 0.9 s | 8 MB |

`git status` takes 0.4 s in the last one. That was the trial. The built one, with git in its own sandbox, and for a model
that answers at once, so that each command also waits for the look after the one before:

| Each command takes, with `/undo` off → on | 50 files | 65,000 files |
| --- | --- | --- |
| It changes nothing, no sandbox | 5 → 83 ms | 6 → 636 ms |
| It changes a file, no sandbox | 5 → 177 ms | 5 → 593 ms |
| It changes nothing, sandbox | 51 → 120 ms | 63 → 674 ms |
| It changes a file, sandbox | 51 → 239 ms | 50 → 784 ms |

About half of that is the look before the command. The other half goes on while a real model thinks. On a Mac capy asks
`xcrun` once where the real git is, as `/usr/bin/git` looks for it at every call, for 30 ms.

**It must never be in the way.** Codex's version was on for everybody, [caused problems for people who didn't use
it][cx-back], and was removed. So:

| Case | What happens |
| --- | --- |
| The first record isn't ready after 4 s when a command wants to run | It runs, and what it changed stays |
| The first record takes over 20 s, or three others over 2 s | capy stops recording commands in this thread. File tools go on. `/undo` says so |
| The folder is the home folder, one above it, or holds `~/.capy` without ignoring it | Commands aren't recorded |
| A folder without git: over 20,000 files or 500 MB | The same |
| Over 200 repositories inside | The same |
| No git program, or git fails | Commands aren't recorded, file tools are |
| The store is over 1 GB | It is deleted and begun again. `/undo` goes back to there |

**Old records.** A store goes with its thread, which also works when an older capy removes the thread. Otherwise it is
deleted 7 days after the thread was last used, with the check for old threads that runs already. capy never cleans up
inside a store, so there is no `git gc` that can fail or leave gigabytes: OpenCode had [170 GB][oc-170], Codex's
app [263 GB][cx-263].

**When capy ends** while git still works, git ends too, with a second signal like commands (`src/group.rs`), and before a
new version takes over the process. A git that went on would write into the store while the next capy already uses it. A
capy that is killed can't do that. So the next one also copes with what is half done:

- A new store is made beside its place and renamed. Of 1,500 `git init` that were killed in their first 9 ms, 164 left
  something that capy couldn't use any more, for example a `config.lock`, or a `HEAD` without `objects`.
- A file `unfinished` is there from the copy of the project's index to the end of the first look. With it, the index is
  made again: it may still name converted contents.

There is no setting. An older capy ignores a config file with a key that it doesn't know, and the limits above decide
better than a switch that is found when the disk is full.

- *Rejected: a store for each project.* It would save the first record of each new thread, but needs cleaning up inside,
  between threads that write at the same time.
- *Rejected: copies through the file system* (`clonefile`). 2 s and 24 MB for each record in the big repository, and
  many Linux file systems can't do it.
- *Rejected: `git stash create` or hidden refs in the project.* It changes the project's repository.

### Special files

| Case | Tried | Result |
| --- | --- | --- |
| Submodules, repositories inside | Yes | Git sees them as one entry. capy lists the files in them separately, by their own `.gitignore`, so they are covered |
| Links | Yes | The link is recorded, not what it points to |
| Rights | Yes | Git keeps only the x bit. A deleted file with `0600` would come back with `0644`, so the step keeps the rights as well |
| Over 1,000 ignored files outside of ignored folders | No | The others aren't named when they change |
| Only the case of a name changed, on a file system that ignores case | Yes | Not seen. The content is right, the name stays |
| A file became a folder, or the other way round | Yes | First what goes away, then what comes back. If the place is taken by something of the user's, the file stays away and is named |
| Empty folders | No | Not recorded. A folder that is empty because capy's files went away goes too |
| During a merge or rebase | Yes | The text with the conflict marks comes back. Git's own state isn't touched |

## 5. While other things go on

| Case | What happens |
| --- | --- |
| A turn runs | `/undo` doesn't run: `capy is still working. Esc stops it, then /undo`. A turn that was stopped can be taken back |
| Messages that wait | After Esc they are in the input box already. What comes back goes above them |
| A background task from the turns that go | The panel names it, and Enter stops it first: it would write again. Files that changed while it ran, outside of capy's steps, stay and are named: nobody knows whose they are |
| A task that began before | It goes on. If its end was told in a turn that goes, the model is told again with the next message |
| A command that a steer moved to the background | Its step ends when it is moved. After that it is a task |
| Sub-agents | `explore` changes nothing. One from the turns that go is stopped, and its report is dropped. One from before counts like a task from before |
| `general` (later) | Its steps are capy's, with its number. Steps that overlap count as one |
| Another capy in the same folder | It counts like the user: what it changes stays. Only during a command of this thread it is the gap of section 2 |
| `/compact`, or compaction in the turn | Goes with it: the model gets the full conversation from before again. If that is too long, the next message compacts it as always |
| Model and effort | Stay as they are now |
| Quit, another window, resume | The records are on disk. `/undo` and `/redo` work after a restart. All windows show the same; the message comes back only in the one that asked |
| Crash during a command | The step has no end. Its files stay, and the panel says that it was interrupted |
| Crash during the undo | The state before it is in the journal first (`undo_started`), then come the files, then `turns_undone`. `/undo` again does the rest, and `/redo` still knows all of it |
| A thread that isn't saved | Files aren't recorded, as nothing of it may be on the disk. The messages can be taken back |

**The model.** Going back takes away the end, and the beginning stays the same to the byte. Tried with a stand-in for
Claude's API: system prompt, tools and messages were equal to the last request before.

- **Thinking stays valid.** Claude ties a thinking block to [what comes before it][a-prefix], and Opus 5.6 refuses a
  request where that was changed. The same content in a new request passes, and the newest blocks may be left out.
- **The cache** of the beginning can still be used if it is less than five minutes old. Afterwards the next request
  writes it again, as after any break: $0.50 for 100,000 tokens with Opus.
- **It isn't told.** When files stay that belong to the taken-back work, the model finds them as it would find any edit
  of the user's. *Rejected: a note about it*, as it would bring back what the user wanted gone.

## 6. The journal

The journal stays append-only. New records, which older versions skip:

| Record | Fields |
| --- | --- |
| `file_step` | Written twice, before the step and with `done` after it. `turn`, `call_id`, `files`: for each file the `path`, the state `before` and `after`, `mode`, and whether git changed it (`by_git`), it was there earlier (`came`) or somebody else changed it in the last moment (`theirs`). For a command also `ran`, `tree` (all files before it, for when capy doesn't live to see its end, and for what the command read), `ignored`, `git` (how it moved, commits), `unknown` (why it isn't recorded). `tasks`: what changed between steps while these ran. Over 1,000 files are a content of their own (`more`) |
| `undo_started` | The files with the state before and after, written before the first one is touched |
| `undo_stopped` | It didn't get to its end, and this is what it did. Written when the thread is opened the next time |
| `turns_undone` | `turn`: all records before this one that belong to this turn or a later one don't count for the conversation. `back`, `gone`, `stays` for the line. The undo itself, as a step |
| `turns_redone` | `undone`: the seq of the `turns_undone` that doesn't count any more |

**An undo is a step like others.** Steps are never forgotten, only turns are. So a later `/undo` over a place where
something was taken back already follows the same rule without a special case (tried, with 94 undos in the middle), and
`/redo` is taking back that one step.

**Older versions.** They would skip `turns_undone` and send the turn to the model as if it still stood. The format
number can't stop that; it is in the first record. So right before it, in the same write, capy puts a message that
belongs to the turn that goes:

```json
{"type":"user_message","turn":2,"shown":"(capy) Taken back from “make the parser faster” on","note":true,"content":[…]}
```

For a new version it goes with the turn. An older one shows it and sends it: *the user took back their message "…" and
everything after it, the files are as they were, go on as if it had not been said*. Tried with today's capy: it opens
the thread, sends the note, and goes on.

- *Rejected: cutting the turn out of the file.* Older versions would read it perfectly (tried). But the journal would no
  longer be append-only: `/redo` would need a second file, and a mistake here would lose a thread, not a turn.
- *Rejected: a new thread for each undo*, like a fork. `-c`, other windows and the cost would be split.

| What is shown | After an undo |
| --- | --- |
| Cost and tokens | The same. The money is spent, and `usage` records always count |
| The context display | What the last remaining reply took, estimated until the next one |
| `capy threads`: turns | Without those taken back. An older version counts them |
| `capy threads`: title | The first message that is still there. If there is none, the old title stays until the next one |
| The conversation | The turns are gone. In their place a line until the next message, as in section 7 |

## 7. The TUI

`/undo` and `/redo` are in the command palette, under `thread`. The panel takes the place of the input box, as for an
approval.

| Where | Text |
| --- | --- |
| Palette | `/undo` `Take back your last message and its changes` · `/redo` `Put back what /undo took` |
| Panel, keys | ` Enter take back · Esc leave `; a long list also `PgUp PgDn scroll` |
| Panel, looking | `Looking at what changed…`, when it takes over 0.2 s |
| Panel, no file | `No files changed` |
| Panel, a file | `goes back`, `goes away … new`, `comes back … deleted`, `stays`. For a command: `changed while … ran`, `deleted while … ran` |
| Panel, why a file stays | `you changed it too` · `has text of yours from src/tree.rs` · `changed while task 3 ran` · `capy stopped while a command ran` · `git moved it to try-simd` · `over 10 MB` · `can't be read` · `its record is gone` · `git ignored it, so capy has no copy` · `something else is in its place` · `it is older than the command` · `it isn't an ordinary file` |
| Panel, an ignored file | `.env changed while … ran. capy has no copy of it` |
| Panel, git | `1 commit stays: 3f2a9c1` · `capy switched from main to try-simd. That stays` · `capy moved main to another commit. That stays` |
| Panel, commands not recorded | `2 commands ran, and what they changed stays: this folder is too large`, or `this is your home folder`, `git isn't installed`, `this thread isn't saved` |
| Panel, a task | `Stops task 3   npm run dev`, and the key is ` Enter stop and take back ` |
| Panel, changed since | `Something changed in the meantime. This is the new list` |
| Line in the thread | `↩ Took back "make the parser faster" · 2 files back, 1 gone, 1 stays · /redo` |
| Below it, for each file that stays | `README.md stays, you changed it too`; when writing failed, `src/parser.rs stays: permission denied` |
| After `/redo` | `↪ Put back "make the parser faster" · 3 files` |
| Toast, nothing there | `Nothing to take back`; `Nothing to put back` |
| Toast, too late | `/redo only works until the next message` |
| Toast, at work | `capy is still working. Esc stops it, then /undo` |
| Toast, older process | `This thread's background process is an older capy that can't undo. It switches to this version when it is idle` |

- Enter counts only 0.3 s after the list is there. Otherwise the Enter that sent `/undo` could answer it.
- At most 12 lines of files are shown, first those that stay, then those that go away, then those that go back. Then
  `and 14 more`, and the list scrolls.
- The two answers in the border can be clicked.
- The line in the thread and what stays are there until the next turn begins.
- **The input box.** The message goes above what is there. If that is still the text that the last `/undo` put there, it
  is replaced instead, and `/redo` takes it out again. Text that the user changed is never removed.
- Names are cut in the middle, and the reason goes before the name does.
- *Not in the first version: a shortcut.* Esc twice does this in Claude Code. In capy Esc stops a reply, and people
  press it more than once.

## 8. Protocol and `capy -p`

Additive, version 1, capability `undo`.

| Method | Params | Result / errors |
| --- | --- | --- |
| `undo.preview` | `turn` (without it: the last one with a message of the user's) | `{turn, shown, files, stays, ignored, commands, commits, branch, unrecorded, tasks, unchecked, token}`. `busy`, `nothing_to_undo`, `upgrading` |
| `undo.apply` | `turn`, `token` | `{text, images}` for the input box. `stale`: something has changed, ask again |
| `undo.redo` | | `{}`. `nothing_to_undo`; `stale`: a message was sent since |

Events, durable: `turns_undone` (`turn`, `shown`, `back`, `gone`, `stays`) and `turns_redone`. A client that knows them
drops the turns; one that attaches later gets everything that happened, in order, and drops them too. The message of
section 6 comes right before, with `note`, and an older client shows it.

`seq` has gaps: the records of steps are only in the journal.

`capy -p` records too, so that `capy -c` and `/undo` can take back what a script did. It has no command for it: nobody
would see the question. The output formats don't change.

## 9. The sandbox

What `sandbox.md` leaves to this design, and how the two work together:

- **capy's git calls for the record run in a sandbox of their own**, also when it is switched off for commands. Only
  the git folder of this record is open for writing, and the network is closed. The settings of these calls already keep
  the project's git config from running anything, so this is a second wall. On Linux it is the way that commands get as
  well (`sandbox.md`, section 9): Landlock, bubblewrap or an older Landlock. Landlock closes TCP only, and that from
  Linux 6.7 on; bubblewrap closes all of the network. Each git call takes 1.5 ms longer with Landlock and 7 ms with
  bubblewrap. Where the system has no sandbox (neither of them, or capy inside another one), git runs without it.
- **Commands can't reach or forge the record**, as `~/.capy` is closed to them. It is so on macOS, with Landlock from
  Linux 7.1 on, and with bubblewrap. **They still can:**
  - without a sandbox: they can read, change and delete all of it.
  - with an older Landlock (Linux 6.2 to 7.0, without bubblewrap), through a program outside that does something for
    them: systemd (`systemd-run --user`), Docker. What the command does itself is refused.
  - in part with any Landlock: a command can change times and permissions of files in the record, but not their
    content. If git can't read it then, files stay as they are, and nothing wrong is put back.
  - in part before Linux 6.12 without bubblewrap: a command can end capy or its git with a signal. The step then has no
    end, as after a crash, and its files stay.
- **An undo can't be led astray.** A command that outlives its task could put a link in the place of a folder just when
  capy writes there, to a place that is closed to itself. So capy holds the folder open that it looked at, and does
  everything in there.
- **A changed git hook goes back.** `.git` isn't in the record, but a hook runs later and outside the sandbox. So capy
  looks into the repository's `hooks` folder before and after each command. Settings in `.git/config` that name programs
  stay; the sandbox has pointed them out under the command. With over 200 hooks, or when the folder can't be read, they
  aren't looked at.
- **Caches, temp folders and folders opened with `/allow` aren't part of an undo**, only what capy's file tools do
  there. They can be huge, and other programs write there. The line `Not checked: …` covers them.
- **A refused call is no step.** A file tool that the rules stop leaves no record, nor does a command that isn't
  started. One that meets something closed on its way is a step like others, with what it did change.
- **What a command leaves running** goes on alone, in each sandbox, and a file that it still writes stays: it changed
  after the command.
- **A folder with something closed in it.** With Landlock commands can't make or delete anything directly in it, only
  change the files there. capy can, and an undo needs it: it writes a new file and renames it.
- **What the user opened stays open** after an undo. It was their decision, and `/sandbox` shows it.
- **`rm -rf` in the project still asks.** The record doesn't have ignored files, such as `.env` or a local database, and
  it can be switched off by its limits. It could go for files that are all in the record, later.

## 10. What others do

Read on 2026-12-25: documentation, issues, and OpenCode's and pi's code at fixed commits. None of it was run.

| | Files | The user's own edits | Where it went wrong |
| --- | --- | --- | --- |
| [Claude Code][cc] | What its edit tools touched. A file that only a command changed "isn't tracked" | "Can be lost" in a file that Claude edited | It [reports success][cc-bash] and leaves the commands' changes. Rewound messages can come back if you quit before the next prompt |
| Codex CLI | None. `/undo` was [removed][cx-out] in December 2025, its code [in April][cx-code] | | It has [570 reactions][cx-back] asking for it back. Its app's snapshots [filled a disk][cx-263]. The app's undo [skips submodules][cx-sub] |
| [OpenCode][oc-tui] | Before and after each step, with [git and a store of its own][oc-snap]. Only in a git repository | Lost when made while a turn runs, [also when the model only read][oc-hand]; [reproduced in version 2][oc-other] | Version 1 put the whole tree back: [15,232 files][oc-15k] |
| [Gemini CLI][gem] | What its edit tools changed. Checkpoints with git are off by default | Not touched, it says | You have to tell the model yourself when only the files went back |
| [Cline][cline] | Everything after each tool call, with git | Not mentioned | [90 seconds][cline-90] before each request in one project |
| [Aider][aider] | Commits each edit in the project, `/undo` takes back the last | Commits them first | The history belongs to the user |
| pi | None. [`/tree`][pi-tree] goes back in the conversation; an [example][pi-ex] uses `git stash` | | |

What follows from it:

| Decision | Because of |
| --- | --- |
| Commands count, too | Claude Code |
| A record around each step, not each turn, and nothing else is written | OpenCode |
| Limits that switch it off by themselves, stores that are deleted whole | Codex, OpenCode, Cline |
| The undo is on disk at once, not with the next message | Claude Code |
| The panel says what stays and why | All of them |

## 11. What was tried

Before it was built. All in throwaway folders, in a sandbox without access to the home folder, and without a real model.
The trial's rule was a small Python program with the real git.

| Question | Result |
| --- | --- |
| Is the rule right? 175 threads with real files: 2,922 random edits by capy and 1,313 by hand; edits, new files, deletions, renames, rights, links, folders; 94 undos in the middle | All as an independent log says. No line of the user's lost. Every undo could be undone exactly |
| The same in memory, with copies and text that moves between files: 398,530 and 126,904 threads | None lost with the check. Without it, in 3.7% of the first ones |
| The two simpler rules in the same 175 threads | Lost lines in 131 (each turn) and 153 (the whole folder) |
| Git moves: commit, switch, merge, `reset --hard`, stash, `checkout` | As in section 3, 8 of 8 |
| Today's capy on a thread with these records | Opens it. Without the note it sends the turn as if nothing had happened, with it the model is told |

The first version of the rule passed 101 threads and was still wrong. That is why the test in step 2 has to be large.
It was right about the code as well: 24 threads on the disk passed, and among the first 1,200 were a copy of a file that
the user had deleted (section 2), and three cases where a file stayed or wasn't named for a wrong reason.

**With the real model** (Opus 5.6, low effort, one thread, about $0.10): a turn with signed thinking, a turn with thinking
and tools that was taken back, and one more. The request after the undo was accepted with the thinking of the first turn,
and it read 12,336 tokens from the cache, which is all up to the end of that turn; 196 were written.

## 12. Steps

Each is useful on its own.

| Step | What | Tests |
| --- | --- | --- |
| 1 | The messages: journal, `/undo`, `/redo`, the panel, the line. The panel says that files stay, and which ones the file tools changed | The request afterwards is equal to the one before, to the byte, with thinking; resume; compaction in between; steers, images and skills come back; tasks and reports are told again; two windows; an older version reads it; usage, turns, title; crash between each two writes |
| 2 | Files that `edit_file` and `write_file` changed, with the rule and the check. Also ignored ones and other folders | **The random test:** the rule as a function without a disk, 100,000 threads in some seconds with a fixed start number, against an independent log; and 300 threads on a real disk. No line by hand is ever lost, capy's are gone, `/redo` gives back exactly what was there. A rule without the check has to fail it |
| 3 | Files that commands changed: the store, the limits, git's moves, commits, approved commands, ignored files, tasks | The random test with commands; the project's `.git` has the same content afterwards; line ends, git-lfs, UTF-16; submodules; a merge in progress; each limit; `git gc --prune=now`; an edit during a command is named and comes back with `/redo`; a slow git doesn't hold up a request |
| 4 | `↑` and `↓` in the panel choose how far back | The same result as `/undo` several times |
| 5 | `Tab`: files and messages, only files, only messages. After "only files" the model is told with the next message | The rule stays the same |
| 6 | Perhaps: merge a file that both changed | Decided by how often files stay |

The first release is after step 3, and this much is built.

[cc]: https://code.claude.com/docs/en/checkpointing.md
[cc-bash]: https://github.com/anthropics/claude-code/issues/87575
[cx-back]: https://github.com/openai/codex/issues/9203
[cx-out]: https://github.com/openai/codex/pull/8424
[cx-code]: https://github.com/openai/codex/pull/19481
[cx-263]: https://github.com/openai/codex/issues/54955
[cx-sub]: https://github.com/openai/codex/issues/12792
[oc-tui]: https://opencode.ai/docs/cli/tui/
[oc-snap]: https://github.com/anomalyco/opencode/blob/1df3dca34ca83a4894fb6c1bf90c84ebbb2cf3ac/packages/core/src/snapshot.ts
[oc-hand]: https://github.com/anomalyco/opencode/issues/55121
[oc-other]: https://github.com/anomalyco/opencode/issues/54026
[oc-15k]: https://github.com/anomalyco/opencode/issues/53560
[oc-170]: https://github.com/anomalyco/opencode/issues/17753
[gem]: https://github.com/google-gemini/gemini-cli/blob/main/docs/cli/rewind.md
[cline]: https://docs.cline.bot/core-workflows/checkpoints
[cline-90]: https://github.com/cline/cline/issues/13131
[aider]: https://aider.chat/docs/git.html
[pi-tree]: https://github.com/earendil-works/pi/blob/3065853127b223e54ad207b45bb29f8bfda23239/packages/coding-agent/docs/sessions.md
[pi-ex]: https://github.com/earendil-works/pi/blob/3065853127b223e54ad207b45bb29f8bfda23239/packages/coding-agent/examples/extensions/git-checkpoint.ts
[a-prefix]: https://platform.claude.com/docs/en/build-with-claude/preserved-thinking/prefix-checks

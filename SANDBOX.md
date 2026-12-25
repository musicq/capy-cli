# The sandbox

On macOS and Linux, the commands and file tools of capy reach your project and
little else. The rest of your home folder, your keys and other projects are
closed until you open them. It is on by default.

It is a fence, not a prison. It stops accidents, curious commands and most bad
scripts. Read [what it doesn't protect from](#what-it-doesnt-protect-from)
before you rely on it.

macOS brings what it needs. On Linux it depends on the system: see
[Linux](#linux).

## What is open

| | Read | Write |
| --- | --- | --- |
| The project: the git repository you started capy in, or the folder if there is none | yes | yes |
| Temporary folders, and the caches of npm, pnpm, cargo, go, pip and other tools | yes | yes |
| Installed tools, `~/.gitconfig`, skills, system folders | yes | no |
| The rest of your home folder, other users, other disks | no | no |
| `~/.capy`, ssh and gpg keys, the keychain | no | no |
| Docker, the clipboard, opening apps, system windows, other running programs | no | no |
| The network, with the ports of your own computer | yes | yes |

Commands also don't see variables of your environment that look like secrets:
the API keys capy uses, names with `KEY`, `TOKEN`, `SECRET`, `PASSWORD` and the
like, and values with a password in a URL. `.env` files in the project stay
readable.

If you start capy in your home folder, there is no project, so nothing of yours
is open.

## Opening something

When a command meets something closed, it fails as usual and its row says what
was closed. Nothing pops up. If capy needs it for the task, it asks, and you
choose for how long:

- **Once**: until this reply ends
- **In this thread**: also after you resume it
- **In this project**: for all threads in this repository and its worktrees

You can also open things yourself, even while capy works:

```
/allow ~/Documents/api.md             read it, in this thread
/allow ~/code/shared write            read and change it
/allow ssh project                    use ssh, in this project
/allow $STRIPE_TEST_KEY always        let commands see a variable, everywhere
```

| Name | What it opens |
| --- | --- |
| `ssh` | git over ssh: an agent and your ssh config, [not the key files](#ssh) |
| `gpg` | Signing commits |
| `keychain` | The macOS keychain, on macOS only. macOS may still ask you |
| `gh` | GitHub's command line, with its login |
| `docker` | Docker. A container can reach every file on your computer |
| `clipboard`, `apps` | The clipboard; opening and controlling apps. macOS only |

Commands that need your approval anyway, such as `git push`, open what they need
for that one command. The question lists it.

`/sandbox` shows what is open and closes it again. `/sandbox off` switches the
sandbox off in this thread. The border of the input box says `no sandbox` for as
long as it is off.

What you open for a project or for good is in `~/.capy/sandbox.toml`, which you
can edit:

```toml
enabled = true              # false: no sandbox, in any thread

[[always]]
what = "ssh"

[[project]]
path = "/Users/me/code/shop"   # the main checkout; worktrees belong to it
what = "~/code/shared"
write = true
```

### ssh

A program that may read a key file can be made to give the key away. So
commands never read yours: they use an agent, which signs with a key and keeps
it. The question for `ssh` says which keys that means.

- **Your agent has keys**: commands use that agent.
- **It has none, or there is none**: capy starts an agent of its own with your
  keys that have no password: the usual names in `~/.ssh` and those your ssh
  config names. It ends with capy.
- **Your keys have a password**: run `ssh-add` first. On macOS, where ssh can
  take the password from the keychain, the ssh programs can read these files as
  long as no agent has a key. What a command can get that way is of no use
  without the password.

With an open agent a command can log in wherever your keys let you, for as long
as `ssh` is open.

For `capy -p` see [HEADLESS.md](HEADLESS.md#the-sandbox).

## Linux

capy uses the first of these that works. `/sandbox` says if something is left
open.

| What your system has | What you get |
| --- | --- |
| Linux 7.1 or later | Everything on this page. Nothing to install |
| [bubblewrap](https://github.com/containers/bubblewrap) (`bwrap`) | Everything on this page. Closed files look as if they weren't there |
| Linux 6.2 or later, without bubblewrap | Files and variables. **Sockets of other programs stay open**: Docker's, your ssh agent's, and those of your desktop and of systemd, through which a command can start a program outside the sandbox |
| None of these | No sandbox for commands. capy says so at the start, and the border says `no sandbox`. The file tools still keep to the rules, and commands still don't see your secret variables |

So on most systems of today, installing bubblewrap is worth it:
`sudo apt install bubblewrap`, for example. Ubuntu 24.04 and later don't let it
start without an AppArmor profile that allows it; capy then goes on to the next
row. In a Docker container bubblewrap usually can't start either, and Landlock,
which the other two rows use, does.

What else is different from macOS:

- **Without bubblewrap**, a folder with something closed in it can't be listed,
  and nothing new can be made directly in it. If you `/allow ~ write`, for
  example, commands can write into the folders in your home folder, but
  `touch ~/x` fails.
- **What isn't there can't be opened for writing.** Make the folder first.
- **Signing with gpg without bubblewrap** needs the line `lock-never` in
  `~/.gnupg/gpg.conf`, since gpg can't make its lock files.
- **With bubblewrap**, a command isn't over before everything that it started is,
  also after `nohup server > log &`. Have capy start it as a background command.
- **Programs installed with snap**, and those that need more rights than you
  have (`ping` on some systems), don't start.

## When a tool doesn't work

- **`swift build`, Bazel, Chrome in browser tests**: they start a sandbox of
  their own, and that can't start inside this one, except with bubblewrap. The
  result tells capy which option switches theirs off, for example `swift build --disable-sandbox`.
- **Debuggers** (`lldb`), `sudo`, `ps` and `crontab` don't run in it. Run them in your
  own terminal.
- **`git worktree add ../x`**, or anything else next to the project, needs
  `/allow` for that folder, with `write`.
- **`npm install` from a private registry** needs `/allow ~/.npmrc project`.
- **A server that an earlier command started** can't be stopped with `kill` by a
  later one. Have capy start it as a background command: it can stop those.
- **A database on this computer** is reachable through its port, not through its
  socket in `/tmp`.

## What it doesn't protect from

- **Sending your project away.** The network is open, so a command can send
  whatever it can read, and that includes a `.env` in the project.
- **Use of your ssh keys, once `ssh` is open.** A command can't take a key with
  it, but it can log in with it.
- **Docker, once it is open**, and what you open with `apps`: both can reach
  everything.
- **What runs outside later.** A command can change a `Makefile`, a
  `package.json`, a git hook or a cached package, and it runs with all your
  rights when you use it in your own terminal. capy points out changed git
  hooks, and nothing else of this.
- **Services on your computer** that listen on a port, such as a database
  without a password.
- **Other programs' environment, on macOS.** A command can read the environment
  of programs you started yourself, and with it a key that you `export`ed in the
  terminal. capy hides its own, not that of others.
- **MCP servers.** They come from your own config and run outside the sandbox.
- **Names.** A command can find out whether a closed file exists, and which apps
  are running.
- **On Linux without bubblewrap:** your other open terminals, whose text a
  command can read and write; the times and permissions of closed files, which
  it can change; and before Linux 6.12, other programs of yours, which it can
  stop.
- **Faults in the system's sandbox**, or in capy.

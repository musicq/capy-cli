# The sandbox

On macOS, the commands and file tools of capy reach your project and little
else. The rest of your home folder, your keys and other projects are closed
until you open them. It is on by default.

It is a fence, not a prison. It stops accidents, curious commands and most bad
scripts. Read [what it doesn't protect from](#what-it-doesnt-protect-from)
before you rely on it.

On Linux there is no sandbox yet: everything works as before, with all your
rights, and the border of the input box says `no sandbox`.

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
| `ssh` | git over ssh: the agent, your ssh config, and the key files for the ssh programs only |
| `gpg` | Signing commits |
| `keychain` | The macOS keychain. macOS may still ask you |
| `gh` | GitHub's command line, with its login |
| `docker` | Docker. A container can reach every file on your computer |
| `clipboard`, `apps` | The clipboard; opening and controlling apps |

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

For `capy -p` see [HEADLESS.md](HEADLESS.md#the-sandbox).

## When a tool doesn't work

- **`swift build`, Bazel, Chrome in browser tests**: they start a sandbox of
  their own, and that can't start inside this one. The result tells capy which
  option switches theirs off, for example `swift build --disable-sandbox`.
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
- **Your ssh key, once `ssh` is open.** Ordinary commands can't read the key
  files then, but `ssh` itself can be made to print them. Open `ssh` only where
  you would trust the commands with the key. If the key has a passphrase, it is
  still encrypted in what they get.
- **Docker, once it is open**, and what you open with `apps`: both can reach
  everything.
- **What runs outside later.** A command can change a `Makefile`, a
  `package.json`, a git hook or a cached package, and it runs with all your
  rights when you use it in your own terminal. capy points out changed git
  hooks, and nothing else of this.
- **Services on your computer** that listen on a port, such as a database
  without a password.
- **Other programs' environment.** A command can read the environment of
  programs you started yourself, and with it a key that you `export`ed in the
  terminal. capy hides its own, not that of others.
- **MCP servers.** They come from your own config and run outside the sandbox.
- **Names.** A command can find out whether a closed file exists, and which apps
  are running.
- **Faults in macOS's sandbox**, or in capy.

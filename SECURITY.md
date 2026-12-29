# Security

## Reporting a hole

Please don't open an issue for it. Report it privately on GitHub: [Report a
vulnerability](https://github.com/musicq/capy-cli/security/advisories/new) (the
repository's *Security* tab). Only the maintainer sees it.

Say what somebody could do with it, the version (`capy --version`) and the
system, and the steps, as short as they can be. `capy doctor` prints a page about
your setup that has no keys in it. Leave real keys and private files out of the
report.

There is no release yet: fixes go to `main`. After the first one they go into the
newest release, and older ones get none.

## What counts

- A command, a file tool or a project's files get past the
  [sandbox](SANDBOX.md): they read or change what is closed, answer capy's own
  question, or get a key from capy's environment.
- Something runs without the question that it should have asked.
- An update is installed that isn't signed with capy's key.
- Another user of the computer can read a thread or reach its background process.
- capy sends something to a place that you didn't set up.

What the sandbox [doesn't protect from](SANDBOX.md#what-it-doesnt-protect-from) is
known, like a command that sends the open project over the network. A way to make
that worse than it is described there is worth a report. That a model can be
talked into something by a text it reads is known too; what counts is what capy
lets it do then.

A hole in a dependency belongs to its own project first. A
[weekly check](.github/workflows/advisories.yml) looks for those that are known.

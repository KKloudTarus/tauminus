# ADR 0054: A Mac app opened from Finder reads `PATH` from the login shell

- Status: proposed. It becomes accepted when the pull request that adds it is merged.
- Date: 2026-12-27

## Context

macOS starts an app opened from Finder, the Dock or Launchpad with
`PATH=/usr/bin:/bin:/usr/sbin:/sbin`. The folders where people install agent
CLIs, such as `~/.local/bin`, `/opt/homebrew/bin` or the one of a Node version
manager, are added by the files of their shell, which the app never reads.

Tauminus looked for programs on its own `PATH`. Opened from Finder it found no
agent CLI, no shell from Homebrew and no `node`, while a terminal inside
Tauminus had all of them, since that starts the login shell (#1205).

## Decision

When the app starts on macOS with exactly that `PATH`, or with none, it runs the
user's login shell once, in the background, and reads the `PATH` the shell ends
up with. Any other `PATH` was chosen by someone and stays.

- **The shell** is the one a new terminal starts, with `-l -i -c`, because many
  installers write to `.zshrc`, which only an interactive shell reads. csh and
  tcsh do not take `-l` beside other options, so they are started under a name
  with a dash, as a terminal does. The shell has a session of its own and no
  terminal.
- **Limits.** The shell has 8 seconds. If it gives no answer, it is asked again
  without `-i`, for 4 seconds, since the files of an interactive shell may wait
  for a terminal or start another program in the shell's place. After that the
  app goes on with the `PATH` it has. A shell that does not answer is ended with
  its process group. So is one that still runs a second after its answer, for
  example in a file for the end of a session. What a shell that ended by itself
  left running goes on, for example an agent that keeps keys, and so does what it
  started in a group of its own.
- **The answer** is printed by one program, between two marks with 128 random
  bits, so the files may print anything, also text of others such as a message of
  the day. Only `PATH` is read, no other variable.
- **The result** is the shell's folders, then those the app had. Entries that are
  not absolute are left out: they would name a program in whatever folder a
  command runs in.
- **Who gets it:** agents started from the New tab menu, and the commands the app
  runs on This computer: the scan for agent CLIs, Git, worktree setup, an SSH
  `ProxyCommand` or `Match exec`, settings sync. So do the search for a Mosh
  client and for the `node` that a YOLO grant names. The first of these wait until
  the reading is over. The window does not, and neither does a terminal, which starts
  the login shell itself.
- **Who does not:** the launchers of the install path, which use absolute paths
  ([ADR 0043](0043-host-installs.md)), and any command that sets or removes
  `PATH` itself.

The value is kept in memory only. The app's own environment does not change:
setting a variable while other threads read it is undefined behaviour on Unix.

A saved scan that found no agent CLI may come from a start that did not know the
`PATH`. So the first New tab of a window scans once more when nothing was found,
also when a check of a CLI failed. It lists the shells again after that scan.
Later it shows what the last scan saved, also when that is nothing.

## Consequences

- An agent CLI, a shell or `node` that a terminal finds is found, also when only
  `.zshrc` names its folder.
- Not found is a folder that the shell adds only at its first prompt (a zsh
  `precmd` hook, `PROMPT_COMMAND` in bash), or one from an interactive file that
  then replaces the shell with another program.
- The files of the user's shell run once more, at each start of the app from
  Finder. What they do in every terminal they also do here, without a terminal.
- With slow files the first scan, Git status or agent start after opening the app
  waits for them, thirteen seconds at most.
- Quitting or restarting the app while the files hang takes about half a second
  longer: the shell and what it started are ended first. An app that is killed or
  crashes leaves them running until they end by themselves.
- Folders added while the app runs count after its next start.
- Other variables, such as an API key set in `.zshrc`, do not reach an agent
  started from the menu. They do in a terminal.
- Only macOS asks the login shell. Linux desktops usually start apps with the
  `PATH` of the user's session, and Windows has no such shell.
- On every system, New tab scans This computer once more per window when the
  saved scan found no agent CLI. A scan from before the update did not know this
  `PATH`, and one from before an install does not know the program.

## Alternatives

- **A list of usual folders** (`/opt/homebrew/bin`, `~/.local/bin` and so on)
  needs no shell, but misses version managers, whose folder has the version in
  its name, and every folder of the user's own.
- **Starting each agent through a login shell** fixes the start, but not the scan
  that decides whether the agent is offered, and puts a shell between Tauminus
  and a program that a YOLO grant names exactly.
- **Reading it before the window opens** needs no waiting anywhere else, but a
  shell with a Node version manager takes a second or more, on every start.

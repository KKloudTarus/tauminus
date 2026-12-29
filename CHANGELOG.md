# Changelog

All notable changes to Tauminus are recorded in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Terminals and agents go on when Tauminus quits, crashes or updates, on macOS
  and Linux ([ADR 0053](docs/adr/0053-session-holders.md)). They come back in
  their tabs with their screen, colours and scrollback, and with what was
  printed meanwhile. Quit names them and offers to end them.
  - On a saved host with the guard helper they also go on without a network. The
    host's page says why a terminal there is not kept.
  - **Updates & dependencies** moves running terminals to a new version of the
    helper without stopping what runs in them.
  - **History after a restart** sets how much scrollback a new terminal keeps.
  - On Windows a terminal still ends with the app
    ([#1143](https://github.com/KKloudTarus/tauminus/issues/1143)).
- An agent CLI typed into a local terminal on macOS now gets a row in the agent
  list, as on Windows and Linux, and it goes when the CLI ends. One that first
  asks for a sign-in or a setup has no row until it is past that, at most the
  mark on its tab. Pi, Oh My Pi from npm and Hermes from Homebrew lose the mark
  their tab had by name
  ([#1052](https://github.com/KKloudTarus/tauminus/issues/1052),
  [#1175](https://github.com/KKloudTarus/tauminus/issues/1175)).

### Changed

- **New tab** hides missing agent CLIs. Choose **Agent CLI settings…** to see
  the full list or rescan the selected computer or host.

### Security

- YOLO starts the exact program you granted, such as Codex's native binary,
  instead of the npm launcher that finds it, and checks its contents right
  before it starts. On Windows nothing can swap it in between. Grants from
  earlier versions need a new review, and a tool started by a wrapper script,
  a version manager's shim or a mapped network drive is no longer offered YOLO
  ([#1144](https://github.com/KKloudTarus/tauminus/issues/1144)).

### Removed

- The workspace-wide terminal limit and the caps on attached agents and
  session holders. Each tab still holds up to 16 panes. Older versions can
  reject a saved workspace with more than 64 terminal panes.
- The tmux and Herdr integrations
  ([#1079](https://github.com/KKloudTarus/tauminus/issues/1079),
  [ADR 0052](docs/adr/0052-remove-tmux-and-herdr.md)).
  - Tauminus no longer finds, attaches to, creates or installs tmux or Herdr
    sessions. An SSH terminal or remote agent on a host without the guard helper
    now ends with its connection.
  - Agents can no longer create worktrees or start workers. Task worktrees you
    create stay. The guard helper no longer has the modes for this, nor for
    supervised Codex and the status hook
    ([#1169](https://github.com/KKloudTarus/tauminus/issues/1169)).
  - Sessions already on your hosts keep running. Open a terminal on the host and
    run `tmux attach` to reach a tmux session.
  - A saved tab that showed such a session stays and opens a new terminal on
    that host.
  - The notice about dropped tmux settings, the tmux command completions and
    the Herdr project origin are gone
    ([#1159](https://github.com/KKloudTarus/tauminus/issues/1159)).

### Fixed

- An agent with no tab, such as one left in another workspace, opens again from
  its row, the command palette, Needs input or its notification, on the session
  it already runs. Rows and palette entries show its CLI's name instead of
  `pty`, and a notification names the CLI before the host and project. The agent
  gets the keyboard only if you are still where you were when you picked it:
  after a key, a click or a move of the keyboard elsewhere, it opens in a tab
  behind or not at all, and a question from a pane that takes the keyboard
  cancels the open
  ([#1186](https://github.com/KKloudTarus/tauminus/issues/1186)).
- On macOS Tauminus opened from Finder, the Dock or Launchpad finds the agent
  CLIs, shells and tools that a terminal finds
  ([ADR 0054](docs/adr/0054-path-from-the-login-shell.md),
  [#1205](https://github.com/KKloudTarus/tauminus/issues/1205)).
- **Transfers** says when a file's folder has not been published yet. A
  collapsed queue stays collapsed when you switch hosts or sections in
  **Host tools** ([#1158](https://github.com/KKloudTarus/tauminus/issues/1158)).
- Changing how a long **Agents** list is grouped no longer stutters
  ([#1028](https://github.com/KKloudTarus/tauminus/issues/1028)).
- Reloading the window no longer ends the terminals in it. Each tab shows its
  running session again, with its screen, title, folder and command blocks.
  The scrollback above the screen comes back only in a terminal that is kept.
- Tauminus now shows Aider, goose, Hermes Agent and Oh My Pi started by hand in
  a local terminal on Linux, and marks the tab of a Kiro CLI that asks you to
  sign in. Another program of the same name in `~/.local/bin` is not taken for
  one
  ([#1130](https://github.com/KKloudTarus/tauminus/issues/1130)).
- Tauminus now shows an agent CLI started from `pwsh` in a local terminal on
  Linux. An agent inside a `&` or `Start-Job` job of that shell is not shown
  ([#1152](https://github.com/KKloudTarus/tauminus/issues/1152)).
- On Windows, Tauminus now shows Codex installed by its own installer, and an
  agent CLI started from Nushell or through a launcher of the same name. An
  agent opened in a window of its own (`Start-Process`) no longer marks the
  pane it was started from
  ([#1154](https://github.com/KKloudTarus/tauminus/issues/1154)).
- Closing an SSH, Mosh or Telnet tab says that the connection ends and the
  remote process is unverified, instead of promising that the process ends.
  For a terminal that is kept on its host it says that the process ends
  ([#1159](https://github.com/KKloudTarus/tauminus/issues/1159)).
- Command-block copy waits for the clipboard write and reports a copy that
  failed, instead of announcing a copy that left older text on the clipboard
  ([#892](https://github.com/KKloudTarus/tauminus/pull/892)).
- A saved pane that cannot reopen says why, and no longer blames the network
  or offers a retry that cannot work
  ([#894](https://github.com/KKloudTarus/tauminus/pull/894)).
- Changes keeps per-file line counts when Git converts line endings
  (`core.autocrlf`) ([#901](https://github.com/KKloudTarus/tauminus/pull/901)).
- Host connection actions in Settings stay inside the pane at small window
  sizes ([#903](https://github.com/KKloudTarus/tauminus/pull/903)).
- Command-block hover actions fit inside the pane when the project path is
  long ([#904](https://github.com/KKloudTarus/tauminus/pull/904)).
- Supervised Codex on Windows explains when the profile path makes its socket
  path too long ([#905](https://github.com/KKloudTarus/tauminus/pull/905)).
- Git status, diff and file paging work on macOS, FreeBSD and BusyBox hosts.
  Launches from Windows network folders that cannot be listed work, and
  reviewed pushes to a `git://` remote no longer stall on Windows
  ([#909](https://github.com/KKloudTarus/tauminus/pull/909)).
- Saved workspaces restore the pane names set with Rename Pane
  ([#918](https://github.com/KKloudTarus/tauminus/pull/918)).
- The Broadcast paused badge stays readable beside the pane controls
  ([#936](https://github.com/KKloudTarus/tauminus/pull/936)).
- **New tab** works while a diff tab is shown, and opens in the diff's project
  ([#1216](https://github.com/KKloudTarus/tauminus/issues/1216)).
- A terminal that ended with its connection no longer offers **Reconnect host**
  once the host is connected again. **New terminal** starts one
  ([#1216](https://github.com/KKloudTarus/tauminus/issues/1216)).
- The question **Allow transfer access** names a saved host by its name instead
  of an internal id ([#1216](https://github.com/KKloudTarus/tauminus/issues/1216)).
- One Escape closes the command palette and the dialogs on macOS, also while a
  word is being typed in a name, a path or a command. Those fields are no longer
  spell checked; messages, descriptions and notes still are
  ([#1216](https://github.com/KKloudTarus/tauminus/issues/1216)).
- Codex, GitHub Copilot CLI and Cline installed with npm on Linux ARM are listed
  under **Agents** when they are started in a terminal, Cline once it is past its
  question whether to trust the folder
  ([#1218](https://github.com/KKloudTarus/tauminus/issues/1218)).
- **Replace** can be chosen when a file sent to an SSH host with Python 3 meets
  a file of the same name. The check for it always failed, so it stayed disabled.
  The old file stays beside the new one, and the finished transfer names it
  ([#1215](https://github.com/KKloudTarus/tauminus/issues/1215)).
- Notifications about transfers and connections name the saved host instead of an
  internal id. Transfers of a host that end within five seconds share one
  notification, which counts the failed ones, and a host that keeps dropping
  raises at most one in five seconds. A click on an agent notification while the
  window reloads opens the session afterwards
  ([#1157](https://github.com/KKloudTarus/tauminus/issues/1157)).

## [0.1.0] - 2026-12-13

The first release of the rebuilt Tauminus: a terminal and coding-agent
workspace across your hosts, organised as Host, Project and Tab. Builds are not
code-signed; see [docs/install.md](docs/install.md#unsigned-builds).

### Added

- Workspace: a Host, Project and Tab tree with an icon rail, drag to reorder,
  tabs, split panes with maximise, named workspaces and restore on start.
- Command palette with a shortcut editor, and a Start screen with a launch
  choice.
- Phone layout with the same workspace at a small window width.
- Terminal: local shells, SSH, Telnet, serial and Mosh.
- Automatic shell integration for bash, zsh, fish and PowerShell: command
  blocks with exit status and run time, Ctrl+Up and Ctrl+Down (Cmd on macOS)
  to move between commands, a sticky command header, and copying a command or
  its output from the palette.
- Command and file suggestions, gated clipboard access, recordings, triggers
  and highlight rules.
- Add host step by step with connection checks and identity verification.
  Import from SSH config, PuTTY, MobaXterm, SecureCRT, CSV or a cloud.
- SSH keys, certificates, agents, FIDO2, ProxyJump, ProxyCommand and proxies.
  Sessions reconnect after network drops.
- Host tools: hosts, keys and vaults, tunnels, two-pane file transfers, scoped
  history and session logs.
- tmux and Herdr session discovery and reattachment.
- Agents: start supported coding agents, such as Codex, on this computer or a
  saved SSH host. Saved hosts run agents in supervised mode; full access is
  available on This computer only.
- One Agents list with each session's status evidence. Send paths, diff lines
  and files to an agent.
- Task worktrees from New tab or the palette, with a review loop.
- Project file tree and editor, Git changes, diff, stage and commit.
- Transfers between hosts, port forwarding and a web preview of forwarded
  ports.
- An encrypted vault on your device for secrets, encrypted history, and no
  account.
- Sync, end-to-end encrypted, through a folder, a git remote or S3-compatible
  storage.
- Production hosts are marked. The command guard is not in this release and
  returns with [#814](https://github.com/KKloudTarus/tauminus/issues/814).
- Signed updates that install in place when you ask. Installers and updates
  are served from download.kkloudtarus.net.

[Unreleased]: https://github.com/KKloudTarus/tauminus/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/KKloudTarus/tauminus/releases/tag/v0.1.0

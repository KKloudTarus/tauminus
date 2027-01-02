# Changelog

All notable changes to Tauminus are recorded in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- The Task worktrees dialog shows the path, branch and commit of a hidden
  checkout after interrupted cleanup, or the private branch and commit if the
  checkout is gone. On Linux, cleanup checks for writers once just after
  unlinking a file. It restores the last save of a writer it detects when that
  writer closes the file, if Tauminus is still running then. If a program
  resolved the path before the rename but opens the file after that check,
  its save is lost even if Tauminus stays open
  ([#1187](https://github.com/KKloudTarus/tauminus/issues/1187)).
- The `tauminus` command for agents. Install it on your `PATH` in **Settings →
  Agents & sessions → Command line**; every terminal on this computer is told how
  to reach Tauminus with it. Tauminus does not answer agent calls yet, so only
  `tauminus guide` works. A `tauminus` file, or a link to anything else,
  where Install would put its own is refused and never replaced, and Remove
  leaves a link you made yourself
  ([#1187](https://github.com/KKloudTarus/tauminus/issues/1187)).
- Windows New tab offers installed user WSL distributions without starting
  them during discovery. Explicit WSL shells keep report-only agent tracking
  when reattached after an app restart.

- A CLI typed into an SSH or WSL terminal, or a macOS one, shows in its row
  whether it works, waits for you or finished when it sends OSC 7501 status
  reports, as Claude Code, Codex and OpenCode do. The terminal answers the
  status query over SSH too. A lost connection keeps the row, marked last
  known. Any program that prints a valid report there can add a wrong row; it
  goes at the next prompt with shell integration, or with the pane
  ([#1184](https://github.com/KKloudTarus/tauminus/issues/1184)).
- A CLI that sends no status reports, such as Gemini CLI or GitHub Copilot CLI,
  typed into a local terminal shows from its screen whether it works, waits for
  you or is idle. The screen rules are Herdr's (Apache-2.0), for 13 agent CLIs,
  and agents started from the app read them too. Session info names the rule and
  its version and holds no text of the screen
  ([#1183](https://github.com/KKloudTarus/tauminus/issues/1183)).
- A `claude`, `codex` or `opencode` typed into a local terminal shows in its
  row whether it works, waits for you or finished, with no setup and no hooks.
  The terminal now answers the OSC 7501 status query Claude Code asks when it
  starts. A report is applied over a hook's, a question before any work (a
  folder trust prompt) leaves no result, and **Send text** stays refused while
  a hook says the agent waits, until a later hook report or a later OSC 7501
  `working`. When a child agent asks a question, the parent's answer keys
  disappear. A terminal that goes on without the app keeps its status
  ([#1181](https://github.com/KKloudTarus/tauminus/issues/1181)).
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
  mark on its tab. Pi and Oh My Pi from npm lose the mark their tab had by name
  ([#1052](https://github.com/KKloudTarus/tauminus/issues/1052),
  [#1175](https://github.com/KKloudTarus/tauminus/issues/1175)).

### Changed

- One status for every agent, started from the app or typed into a terminal:
  **Needs input**, **Failed**, **Done**, **Working**, **Idle** and **Unknown**,
  each with its own mark and colour. A turn that ended and you have not looked
  at is **Done**, also without a reported result, and a failed or stopped one
  is **Failed**. The rail, the Agents heading, the status bar, its popover and
  the phone layout show one count, "1 needs attention", and typed CLIs raise
  notifications too. Clicking a notification on a narrow screen opens the
  terminal while the run is still there. The **Failed** notification setting
  now covers **Interrupted** too
  ([#1182](https://github.com/KKloudTarus/tauminus/issues/1182)).
- On Windows, local terminals run in Microsoft's console host from Windows
  Terminal 1.25 (`conpty.dll` and `OpenConsole.exe`, MIT), shipped with the
  app, instead of the one built into Windows, also for terminals that go on
  without the app, so that an agent shows its status there too. Tauminus no
  longer loads a `conpty.dll` found in the current folder or on `PATH`
  ([#1181](https://github.com/KKloudTarus/tauminus/issues/1181)).
- **New tab** hides missing agent CLIs. Choose **Agent CLI settings…** to see
  the full list or rescan the selected computer or host.
- On Windows, the app process serves all kept terminal sessions from one shared
  bridge thread instead of two per session, so keeping many sessions no longer
  adds hundreds of bridge threads to the app
  ([#1213](https://github.com/KKloudTarus/tauminus/issues/1213)).
- Starting with an undismissed recovery notice checks a healthy workspace file
  once instead of twice, when the file is unchanged and was not written just
  before
  ([#1283](https://github.com/KKloudTarus/tauminus/issues/1283)).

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
  - Agents can no longer create worktrees or start workers through these
    integrations. On this computer the `tauminus` command will do that, once
    Tauminus answers its calls. Task
    worktrees you create stay. The guard helper no longer has the modes the
    integrations used, nor those for supervised Codex and the status hook
    ([#1169](https://github.com/KKloudTarus/tauminus/issues/1169)).
  - Sessions already on your hosts keep running. Open a terminal on the host and
    run `tmux attach` to reach a tmux session.
  - A saved tab that showed such a session stays and opens a new terminal on
    that host.
  - The notice about dropped tmux settings, the tmux command completions and
    the Herdr project origin are gone
    ([#1159](https://github.com/KKloudTarus/tauminus/issues/1159)).

### Fixed

- Opening the file filter of the Inspector no longer takes the keyboard back
  from a file or folder chosen right after it.
- A queued SSH question starts with empty fields instead of showing what was
  typed into the previous question, also for the same endpoint.
- What you typed into a password question stays in the field when you split its
  pane. It is kept in memory only, until you answer or cancel the question
  ([#1314](https://github.com/KKloudTarus/tauminus/issues/1314)).
- A new split made while a password or host key question has the keyboard is
  selected and gets the keyboard. The question stays in its own pane, and
  selecting that pane gives it the keyboard again, so an answer typed there no
  longer goes to another session
  ([#1312](https://github.com/KKloudTarus/tauminus/issues/1312)).
- Closing a dialog no longer takes the keyboard from a menu or another dialog
  opened right after it.
- On Windows, the app uses less memory while several terminals receive much
  output ([#1028](https://github.com/KKloudTarus/tauminus/issues/1028)).
- On Windows, a program that fails to start no longer puts its command line,
  which can hold a password or a token, in the log and the error, and the most
  detailed log names the environment a terminal starts with but no longer
  holds its values
  ([#1187](https://github.com/KKloudTarus/tauminus/issues/1187)).
- Homebrew inventory scans keep links to package helpers unconfirmed, even
  beside a real agent command. Cursor CLI detection accepts only its launcher's
  supported Node switches before the script, so inline evaluation, report
  filenames and syntax checks do not create a Cursor badge or row.

- A host session whose folder confirmation was lost during a restart stops
  retrying after repeated complete but inconclusive lists spanning a minute.
  A closed tab offers its warning after the next start; a tab that reconnects
  shows it in the same run
  ([#1294](https://github.com/KKloudTarus/tauminus/issues/1294)).
- Closing a tab on a saved host no longer forgets a session that still runs when
  the app does not know its folder, or when another lookup found it in a new
  folder during the close
  ([#1297](https://github.com/KKloudTarus/tauminus/issues/1297)).

- A running session on a saved host keeps its recovery record when saving a
  newly found folder fails, for example on a full disk. The app saves it again
  while the session stays connected
  ([#1287](https://github.com/KKloudTarus/tauminus/issues/1287)).
- Dismissing a session warning returns an error after 15 seconds if its host
  leaves a forget command unanswered. The warning stays available for a retry
  ([#1290](https://github.com/KKloudTarus/tauminus/issues/1290)).

- Lost-session warnings stay available until they are displayed and cleanup
  succeeds. Automatic recovery and agent sleep keep unread warnings; closing
  an unread tab leaves its warning available after an app restart
  ([#1233](https://github.com/KKloudTarus/tauminus/issues/1233)).
- Closing a tab while Tauminus still checks whether its lost program runs now
  says when that check takes too long, instead of reporting a finished close.
  Ending a session on a host is also retried when its new folder could not be
  saved ([#1277](https://github.com/KKloudTarus/tauminus/issues/1277),
  [#1278](https://github.com/KKloudTarus/tauminus/issues/1278)).
- On a phone, typing in **Command** keeps the agent of a clicked notification in
  front after a reload, also while the workspace cannot be saved
  ([#1268](https://github.com/KKloudTarus/tauminus/issues/1268)).
- On a phone, Find opened from the expanded **Command** shows its bar with the
  keyboard and keeps the draft
  ([#1286](https://github.com/KKloudTarus/tauminus/issues/1286)).
- Selecting a project brings back the file or terminal it had in front. For a
  file the keyboard stays in the host tree or goes to the file's tab. A split
  that has no room no longer drops a file waiting to open, also from the menu
  of another tab ([#1269](https://github.com/KKloudTarus/tauminus/issues/1269)).
- A split refused at the limit of 16 panes keeps the shown tab and a file waiting
  to open. After the editor closes over a terminal, selecting its project gives
  the terminal the keyboard at once, also while other file tabs remain. A file
  still waiting for its connection opens as before
  ([#1276](https://github.com/KKloudTarus/tauminus/issues/1276)).

- Terminal keyboard focus survives view reattachment while newer focus choices
  and hidden panes keep control of the keyboard.

- Windows kept terminals no longer send input from a write reported as failed.
  An oversized wake packet no longer stops the shared terminal bridge.

- Agent rows found in a terminal and sessions started from the app now share
  one start order inside each group: unread results first, then the oldest
  recorded start, with a stable tiebreak. Output and status updates leave the
  order alone ([#1251](https://github.com/KKloudTarus/tauminus/issues/1251)).
- You can cancel an agent just after answering its question, even while the
  terminal is still sending your answer
  ([#1181](https://github.com/KKloudTarus/tauminus/issues/1181)).
- After a kept terminal reconnects, automatic input waits for the terminal to
  show the output that came back with the connection
  ([#1181](https://github.com/KKloudTarus/tauminus/issues/1181)).
- An agent's question is not answered from its row while a kept terminal is
  being painted again: the picture may show another question or a shell
  ([#1181](https://github.com/KKloudTarus/tauminus/issues/1181)).
- An automatic write, **Send text** or a broadcast decided at a prompt is
  refused while a kept terminal is being painted again after a reconnect, in
  the pane it goes to and in the pane it was decided at, until the prompt the
  picture shows is known
  ([#1181](https://github.com/KKloudTarus/tauminus/issues/1181)).
- No vault password is offered or typed while a kept terminal is being painted
  again: the prompt it was asked for may be gone
  ([#1181](https://github.com/KKloudTarus/tauminus/issues/1181)).
- An agent's last status report before it exits decides its notification, a
  late **Done** waits for fresh status, and a question repeated without its
  text is told once
  ([#1182](https://github.com/KKloudTarus/tauminus/issues/1182)).
- A CLI that quotes a permission question in its answer no longer asks for
  input on those words alone. A new command in a shell without command marks
  no longer inherits the previous command's title or progress in its status
  ([#1183](https://github.com/KKloudTarus/tauminus/issues/1183)).
- A finished agent keeps its **Done** notification when its CLI then clears its
  status, and **Mark as read** no longer drops the notification of a question
  that arrived meanwhile
  ([#1182](https://github.com/KKloudTarus/tauminus/issues/1182)).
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
- When the saved workspace file is damaged, Tauminus says so, keeps the file and
  shows its folder until you dismiss the notice. If the file cannot be set
  aside, it says why and offers to start empty, without deleting anything
  ([#1168](https://github.com/KKloudTarus/tauminus/issues/1168)).
- A workspace from a newer version is refused without rewriting an older recovery
  record beside it. The recovery notice lists a preserved file as missing only
  when nothing is at its path
  ([#1271](https://github.com/KKloudTarus/tauminus/issues/1271)).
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

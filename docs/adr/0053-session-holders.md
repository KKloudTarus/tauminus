# ADR 0053: One process holds each session

- Status: proposed. It becomes accepted when the pull request that adds it is merged.
- Date: 2026-12-23

## Context

[ADR 0052](0052-remove-tmux-and-herdr.md) removed the external programs that
kept a session alive. Since then a terminal ends when the app quits, crashes or
updates, and an SSH terminal also ends when its connection does. An agent that
works for an hour is lost to a closed laptop lid.

What replaces them has to keep the program running, show the same screen after
the app comes back, lose no output and no key, and survive its own updates. It
must not become a second program that users install, configure or have to know.

## Decision

The guard helper ([ADR 0045](0045-guard-helper.md)) gets a mode that owns one
terminal session: a **holder**. Each session has a holder of its own, and the
holder ends with the session. There is no central daemon.

One process per session is the deciding point. A fault, a full memory or a
stuck lock costs one session. Each holder can be updated on its own, and
nothing is left over when the last session ends.

### What a holder does

- It owns the terminal and is the parent of the program. It keeps the last
  512 KiB of output, a model of the screen, and up to 10,000 lines or 1 MiB of
  scrollback.
- It answers what the program asks its terminal (cursor position, colours,
  modes), from what the app said about its terminals. A program that asks while
  no app is there gets an answer.
- It starts the program only when an app attaches for the first time, and
  records that it did before it does. The program waits for that record: if the
  holder is killed first, it never runs. A program that may have started is never
  started twice. This matters for agents, which would otherwise repeat work.
- It reads no further ahead than the app that controls the session, for at most
  2 seconds without progress. Other viewers never slow the program.
- It keeps the end of the program, with the last screen, until the app has seen
  it, for at most 7 days.

A folder has no holder quota. `hold-list` includes every ID with a lock or
socket, even when there are more than 512. Other records fill the remaining
space up to 512. The helper reports `more` only when it omitted records.
The remote reader allows 64 KiB per line and 15 seconds for the whole list.
Without the final marker it rejects the list so a live session cannot look lost.

### Where it is found

`~/.tauminus/hold`, with a folder for each machine below it on Linux, where home folders
are shared. A session has three files: a lock the holder keeps for its whole life, a
socket, and a record. A stop adds a fourth for as long as it runs. The record says when
the program started and how it ended. It names both processes by number and start time,
so that a number the system has given to another process is told apart from them. The
start is the one that the system says, which on macOS is a whole second from `ps`.
Earlier releases noted the clock's time there. That is only near, and fits another
process that got the number within a minute, so it is no proof. Where a start cannot be
read or is only near, the process counts as running and is not killed, unless it is a
holder whose first connection is still open. It holds no secret and nothing the terminal
showed. Terminal content is never written to a disk.

The folder and its files are for their owner only, and a holder accepts only
connections of the same user.

Only the record tells of a program that outlived its holder. `hold-forget` keeps it
while that program may run, until the app confirms that the current view displayed
the warning and informed cleanup succeeds. Attaching a view is not acknowledgement:
a restored background tab can receive the words without anybody seeing them.
Switching saved workspaces and automatic close preserve an unread warning. An
explicit close before display closes the tab for this app run without acknowledging
the survivor; its durable warning is available after Tauminus restarts. A refused
informed cleanup remains retryable. This also applies when a lost session has no
program left, unless the end is known from an ordinary exit, a machine restart or
conclusive discovery. A partial inventory that omits an automatically closing
session is not such discovery and does not authorize stop or forget.

`hold-stop` locks a file of its own, `<id>.stop`, while it runs. Meanwhile not even
an app whose user was told removes the record of a program that goes on, as the stop may
not have read yet which one to end. A second stop of the session waits for the first.

`hold-stop` succeeds once nothing of the session runs. When there was nothing to end it
fails and says that. Any other failure means that the program may still run, for example
because the record cannot be read. It is about the holder that has the session as it
begins. Another one may take the session's name meanwhile, and even the number. So a
record that is read later counts only when that holder wrote it, by its number and
start, or while its first connection is still open. A start that is only near has to
match a record that was read before. Where nobody can tell, `hold-stop` signals nobody
else and fails.

When `hold-stop` fails on this computer, the app opens no other shell in its place. On a
host it goes on trying to end the session. When the host has answered three times in a
row that it cannot end it, the app gives up and its next start tells the user. A stop
that is still on its way says so and does not count, nor does an answer that was cut
off. A helper that does not know those words yet only fails, which counts.
A list that leaves sessions out is no proof that one of them is over. Neither is one
without `lost_is_over` in its first line: the first helpers call a session lost also
when its record cannot be read or its program is another user's. The app then says that
the program may still run.

### Who may connect

Each session has a secret, derived from a key of the user that stays in the
keychain of the device. Both sides prove that they know it over fresh random
numbers and the process number of the holder, so a process between them learns
nothing it could use. There are two roles. Whoever only watches gets a key from
which the other one cannot be derived.

On this computer each side asks the system which process is at the other end and
compares it with the number in the proof. Over SSH the app cannot see that and
takes the number it is told. A program of the same user on the host that put its
own socket in place of the holder's could then pass everything on, and read it.

This protects a session from other accounts and, on this computer, from a program
that listens in its place. It does not protect it from another program of the same user: that one
can read the user's memory and files in any case.

### Coming back

The app says how much output it has shown.

1. If that is still in the holder's memory, the holder sends the rest. The
   screen and scrollback in the app stay as they are.
2. If the lines in between are still in the scrollback, it sends those and
   paints the screen.
3. Otherwise it sends the scrollback and paints the screen.

The app's own model of a session has no scrollback. It hands these lines to the
view, and a view that comes later, such as a page that loaded again, has the
holder send them once more. The user sets how much a new session keeps: 1 MiB
and 10,000 lines by default, up to eight times that. Where older lines are gone,
a line in the terminal says how many.

A page that loads again asks for this on the connection that is open. The
output goes on meanwhile, and the app drops what it has already seen. The holder
answers once its model has read everything the app was sent, or the lines between
the two would be in neither the scrollback nor the screen. The app takes no more
scrollback and no larger screen than a holder can keep, and breaks a connection
that sends more.

The design would have sent the screen before the scrollback. It is not done: with
the default amount the whole comes in a few milliseconds.

What is typed in a tab of this computer before its session is shown waits, and
goes to that session once it is, or to the new shell if there is no session any
more. It is dropped if the app cannot tell. A tab of a host takes no keys until
then.

Keys are numbered by each device. The app sends again what the holder did not
confirm, and the holder drops what it already has. A password that the app typed
is the exception. After 5 seconds without a confirmation it is not sent again,
because what asked for it may be gone and a shell may read it instead. The same
holds for one that was typed while the connection was broken, once the break
lasted that long. The app offers to fill no password once it knows that the host
is out of reach, which takes half a second after a break is noticed.

### When something is wrong

The app says that a session is over only when it knows. These are different:

- **The holder does not answer.** The session stays, its input is locked, and the
  app tries again. If this happens while a session starts, the app ends the
  silent holder before it opens an ordinary terminal instead. On a host, which
  may not answer just then either, it opens the terminal at once and ends the
  silent holder as soon as it can. An agent is not started again at all, and the
  user is asked to try again.
- **The app cannot tell which sessions there are.** It looks three times, or once
  if the list takes longer than a few seconds, and never waits longer than 20
  seconds for it. The tabs then ask once more, all of them together. If that fails
  too, a tab says that its session may still run, and
  offers to look again. A tab of this computer also offers a new shell. None
  opens by itself, and an agent's conversation is not offered to resume. A later
  look takes up only what this run does not have. Closing such a tab does not end
  its program, which comes back in a tab of its own once the list can be read.
  Sessions that no tab names are shown as soon as one of these tabs gets an
  answer. Where no tab asks, the app says that they could not be listed. A
  Telnet, Mosh or serial tab never ran without the app, so it opens anew.
- **The record of one session on a host cannot be read.** The app goes on without
  it, and its tab opens a new shell. The session goes on on the host, where
  `tauminus-guard hold-list` finds it.
- **The holder is gone and its program is not.** The tab says so, with the number
  of the process, or that it may still run if nobody can tell. If the person
  closed the tab before the app looked for the program, the program is ended.
  Where that fails, for example because the program is another user's or nobody
  can tell which one it is, the next start shows the tab again and says so. An
  automatic close, or an explicit close that comes while the app still looks,
  leaves the program running and keeps the warning. The explicit close waits up
  to 10 seconds for that look, and then says that it goes on and that closing
  can be tried again. Removing the host waits 2 seconds for it.
- **The app starts while a local holder is silent.** Its tab shows the session as
  ended in this run of the app. The next start finds it again.
- **The same host name leads to another machine, or the home folder is not
  mounted.** The app compares the folder and the socket with its record. The
  session counts as out of reach. So it does when the folder goes away while the app
  asks what is left of a session: it keeps its record, or tells what it learned last.
- **The keychain cannot be read.** The tab says that the session may still run.
- **A saved host is deleted.** The question before that also counts the kept
  terminals that have no tab. The app connects to the host, deletes it, and only
  then ends its sessions, so a host that could not be deleted keeps them. That
  takes at most 10 seconds, three at a time, and it asks again after a refusal until
  then. A session that was just starting stays forgotten when its host answers late, and
  its program does not run. What cannot be reached or ended by then goes
  on on the host, where `tauminus-guard hold-list` and `hold-stop` find it. A host
  that sync removes, since it was deleted on another device, keeps its sessions
  running.

### At launch and when a tab closes

- With **New local terminal** chosen, a launch opens one new terminal. The
  sessions that the last workspace was saved with stay with it: the app says how
  many run, and **Restore session** shows them. A session that no saved tab names
  gets a tab at once. A page that loads again in the same run of the app is not a
  launch and shows its tabs.
- Closing a tab ends its shell or agent. The holder sends the program and its
  group in front `SIGHUP`, and `SIGKILL` if the program stays. A job in it that
  ignores `SIGHUP`, as one started with `nohup` does, goes on after the shell is
  gone. Any terminal does the same.
- A tab that closes while it still tries to reach its session ends it too. If
  cleanup leaves a recovery warning nobody has read, closing the tab does not acknowledge
  it. The closed tab stays out of automatic restore during the current app run;
  the durable warning is available after the app restarts. Display acknowledgement
  and successful cleanup remove the warning. A refused informed cleanup can be
  retried.
- "Quit and end terminals" ends the terminals that the question names, and waits
  for that 10 seconds at most before the app is gone. One that a tab could not
  show, or that waits behind **Restore session**, was not named and goes on. What
  cannot be reached in time is written down, and ended once its host is connected
  again.

### On a Linux desktop

A desktop may start the app in a unit of the user's service manager. Stopping
that unit, or running out of memory in it, ends every process there. So the
holder starts in a scope of its own then (`systemd-run --user --scope`). It starts
beside the app if there is no such unit, no `systemd-run`, or no holder in a scope
within 3 s. An app that belongs to the sign-in itself keeps its holders there, since a
scope of the service manager would end when the user signs out.

### On Windows

The holder is the same program with the same files, in
`%USERPROFILE%\.tauminus\hold`, with no folder for the machine. What differs:

- The terminal is a pseudoconsole of the console host the app ships, as the
  app's own terminals are (#1181). The system's drops the terminal's answer to
  the OSC 7501 status query, so an agent that asks first, as Claude Code does,
  would report nothing. The holder makes it without asking the terminal where
  the cursor is, since its screen starts empty, so a program starts with nobody
  there.
- The holder loads `conpty.dll` only from beside its own program, by that
  absolute path, and only if it and `OpenConsole.exe` there have their pinned
  SHA-256, by the check the app makes of its own copy. No search path and no
  environment variable names a library. It opens both before it says that it is
  ready and holds them until it ends: the terminal is made only when an app
  attaches, maybe long after. Without both files, or with a changed one, the
  holder uses the system's console host.
- The holder starts without a console and, where the app's job allows it,
  outside that job, and runs from its start: if the launcher ends at once, no
  holder is left suspended. It inherits only the standard input that brings
  the launch.
  A job that forbids leaving keeps the holder in it for as long as the job
  lives. `cargo run`, and with it `pnpm dev`, runs the app in a job that ends
  every process in it when cargo exits, so the sessions of a development build
  end with it and are lost the next time. Started directly, as from the Start
  menu, a build keeps them.
- The program starts suspended. Normally Windows puts it in the session job
  at creation. Some Store apps reject an explicit job list and do not inherit
  the job of the parent. For a Windows app execution alias or an executable
  under a registered package root, the holder creates the program once
  with Windows debugger kill-on-exit protection. It assigns the suspended
  program to the job, then detaches before recording the PID and resuming it.
  The holder never reads program memory or handles debug events. If assignment
  or detach fails, the holder terminates the suspended program and reports the
  error. Whatever ends the holder ends the session: nothing runs
  that nobody can show, and a session on Windows is never orphaned. So once
  the holder is gone, a record that cannot be read, or names no program, is no sign
  there of one that still runs.
- When the program ends, the holder closes the pseudoconsole, which passes on
  what is still in it and then says it has no more. Output is read until then,
  for at most 1 s, since the console passes it on in its own time.
- The holder waits on sockets only, with `WSAPoll`. One thread reads the
  pseudoconsole and one writes to it, each through a pair of sockets in the
  holder's folder, and another waits for the program to end.
- The socket is an `AF_UNIX` one. The folder's access list allows its owner
  alone and passes nothing on. The app checks that again each time before it
  connects, so a folder whose access was widened later is refused. Each side
  asks the system which process is at the other end and checks that it runs
  as the same user.
- `hold-stop` asks by setting an event named after the holder's process and
  its start, which only the same user can open, as `SIGTERM` asks on Unix. Any
  account may make a name in session 0 first; with the start in it, nobody can
  make one ahead for a number. A holder still there 5 s later is ended.
  `hold-stop` opens the holder once, checks its start, and keeps that handle for
  both steps: the event is named by it, and only it is ended, so a process that got
  the number meanwhile is never reached. The start to compare is read while the
  holder's socket is open. When nobody listens it comes from the record. Where it
  cannot be read, the first connection must still be open once the handle is, or that
  process is left alone.
- Ctrl+C is the byte the key types. Windows cannot signal only what runs in
  front, so Interrupt and Terminate are both Ctrl+C, which the holder writes
  before typed input that is still waiting. A hang-up closes the
  pseudoconsole, which tells its programs to close, and a kill ends the job.
- Windows has no `exec`, so a running holder cannot become another release. It
  keeps its release until its session ends. Updates & dependencies says so
  ("Kept until closed") and offers no update for them, while older holders of
  a host still get one.
  The holders run from a copy of the helper in the app's local data folder, one
  folder for each build, which the app keeps open while it runs. An update can
  then replace the app's own files while the holders of the release before go on.
  `conpty.dll` and `OpenConsole.exe` are copied beside it from the app's
  resources, checked and kept open the same way. A release with other files has
  another helper, since the helper holds their pins, so it gets a folder of its
  own. The package decides each time the app starts, and the app keeps its two
  files open while it runs: if either is missing or changed, the helper goes
  into a second folder of the build, with no console host beside it, even when
  an earlier start left a good copy in the first one, and new holders run in the
  system's console host. Holders that run from that copy keep it. If they
  cannot be checked or copied, the app's log says so once.
  A junction above that folder is followed. The folder and the build's own
  folder in it must be no link, and every folder from the drive down stays
  where it is until the copy is pinned, so nothing is written elsewhere. When
  a newer build first starts a terminal, of the other folders, those of other
  builds and the build's own other one, only the
  helper, the two console host files and a partial copy, named
  `.tauminus-guard-<random>.partial`, are removed. A file that a holder holds
  stays, and so does a folder with anything else in it.
- A launch is text. A program, argument, folder or environment that is not valid
  Unicode gets an ordinary terminal. The app sends the program as its own
  terminal finds it, as a whole path, since a name such as `C:tool.exe` or a
  `PATH` folder such as `C:bin` is relative to the app's folder on that drive.
  A name sent as it is, as for the default shell, the holder finds on the
  `PATH` it is given, with `PATHEXT`. It quotes the command line as the C runtime
  splits it, as the app's own terminal does. A batch file (`.bat`, `.cmd`)
  runs through the system's cmd.exe with a line quoted for cmd, as the Rust
  standard library does, so `&` or `%NAME%` in an argument is only text; an
  argument with a line break is refused. The folder of each drive that
  Windows keeps in the environment (`=C:`) is not passed on.
- A process with no environment cannot open sockets without `SystemRoot`. The
  app starts the helper with none, so the holder sets it from the system first.
- A socket closed while output to it is still unread is reset, and the reset
  drops what the holder had not read from it yet. The app sends input the
  holder did not acknowledge again when it connects again, so a broken
  connection loses nothing, but keys typed just before the app itself ends
  can be lost, which on Unix still arrive.

This was tested on Windows 11 build 26300. Windows 10 and an update through the
signed installer were not tried.

### On SSH hosts

The holder runs on the host, so a session goes on without a network and with the
device asleep. The app reaches its socket through a forwarded stream
(`direct-streamlocal`). Where a host forbids that, `hold-connect` carries the
same bytes over a command. Each of those takes one of the sessions that
`MaxSessions` allows a connection (10 by default in OpenSSH), as an ordinary
terminal does. A forwarded stream takes none.

A host that ends a user's processes at sign-out (`KillUserProcesses` in logind)
is recognised. With lingering on, the holder starts in a scope of the user's
service manager. With lingering off, the terminal is an ordinary one, and the
host's page says why.

An app that was updated may have a newer helper than the host. Each session's
record on the device names the release that started it, and the app reaches the
session with that one until the new one is installed. An install never removes
an older release.

Sessions on one connection share its bandwidth. The holder keeps less on its way
the slower the link is: the measured speed times the shortest round trip plus
30 ms, between 16 KiB and 256 KiB. The design said 50 ms of data, which is less
than one round trip on a distant host and would have kept its link half empty.
On a link of 1 MB/s with one session flooding, the echo of a key in another one
went from a median of 442 ms to 26 ms, for 6 % less throughput.
Of 500 keys, 99 % came back within 40 ms at 1 MB/s and within 30 ms at 10 MB/s.

The tests of this pass on OpenSSH 7.4, 8.0 and 10, and on Dropbear 2025.89. The
rule for signing out was tried on Debian 13 with every combination of
`KillUserProcesses` and lingering.

### Updates

An update of the app does not touch the holders. "Updates & dependencies" shows
which releases keep the terminals of this computer or of a host. A running holder
becomes another release when the user asks for it, one after another:

1. The app names a version and a SHA-256, never a path. The holder looks in the
   folder it was installed in, opens the file once without following a link,
   checks its owner, its mode and its hash, and refuses an older version.
2. It writes its state to memory: the screen as the sequences that paint it, the
   numbers around it, the output it keeps, the scrollback, and the keys the
   program has not read.
3. The new release starts beside it, reads that state and keeps it in memory.
   Nothing has changed until it says that it can go on.
4. The process replaces itself with exactly the file it checked. Its number
   stays, so it is still the parent of the program. It gets the state back from
   the one that checked it.
5. The program is not read until the app is back, for at most 2 seconds.

The state holds what the terminal shows and the keys of the session. Another
program of the same user with the right to debug could read it in either process
for that moment. On Linux both forbid that to programs without special rights.
The new release does so before it asks for the state. Where the system lets
programs of one user debug each other, a very short gap stays after each start
of the new release, before it can forbid it.

If anything fails before step 4, the old release goes on and the app is told why.
If the state does not come back in step 4, the new release still has the
terminal, the program, the lock and the socket. Only the screen is lost, and it
says so.

The design wrote the state to a memory file. macOS accepts no `write` to one,
and mapping it needs `unsafe`, which this crate denies. The process that has to
check the state keeps it instead.

The state is made of named parts. Parts and fields are only added. A list in it
names what a reader must know, and one that does not refuses the update.

### What it costs

Measured on this project's macOS development machine with the release build. "Footprint" is what
macOS counts for the process.

| What | Value |
|---|---|
| Holder without output | 1.52 MiB |
| Holder of a shell on a Linux host (aarch64), 2,000 lines of output | 1.3 MiB of its own share (PSS) |
| Holder of an agent with 1 MiB of scrollback | 4.2 MiB |
| Holder with 8 MiB of scrollback | 14 MiB, 22 MiB after an update |
| 64 sessions | 255 MiB |
| The holder confirms a key, median | 0.19 ms idle, 0.05 ms while output floods |
| Coming back, 1 MiB and 8 MiB, without the app and its page | 2.4 to 3.5 ms, 19 ms |
| Start of a session | 6.4 to 7.1 ms |
| Update of a holder, 1 MiB and 8 MiB | 37 ms, 75 ms |

On Windows 11 (build 26300), with the `guard-helper` build: a `cmd.exe` shell
that wrote 2,000 lines and waits for input, 3 s after the app left, median of 5
runs (`what_a_held_shell_costs` in `tauminus-guard/tests/hold_windows.rs`). The
private bytes are what the process alone uses; the working set also counts
the system libraries it shares with every other process.

| Process | Private bytes | Working set |
|---|---|---|
| Holder | 1.84 MiB | 7.12 MiB |
| Its console host (the shipped `OpenConsole.exe`) | 1.99 MiB | 9.38 MiB |
| Together | 3.83 MiB | 16.50 MiB |

Windows 10 was not measured.

## Consequences

- A local terminal, a terminal on a saved host and an agent in either go on when
  the app quits, crashes or updates. Quitting asks what to do with them.
- These still end with the app: terminals on Windows hosts, on a host with
  agent forwarding or another charset, on a host without the helper, and the
  first one on a host that was never connected before.
- On Windows a session ends with its holder, and an update of the helper waits
  until the sessions of the release before have ended.
- A desktop from before Windows holders (#1143) does not look for them. After
  a downgrade, a session a holder keeps on Windows goes on but is not listed,
  and only a release that knows holders shows it again or ends it.
- On a Linux desktop, signing out ends the sessions of that computer when
  lingering is off and logind is set to end a user's processes, or when they run
  under the user's service manager, which stops then. Restarting any computer
  ends them, and the tab says so.
  What signing out of macOS does to them was not checked.
- A kept shell on a host shows no message of the day and no "Last login" line,
  since it does not start through the SSH server.
- A session closed while its host is out of reach ends when the host is connected
  again. Before each try the app takes back on disk that the folder it knows is
  confirmed, and confirms it again when no list showed the session in a folder. So
  a found folder that could not be saved never lets the earlier one end the retry.
  The next try writes a confirmation again that could not be saved. If the app exits
  before that, or during a try, the row can stay unconfirmed. Three consecutive
  complete lists of its saved folder that omit the session, spanning at least a
  minute, stop the ending retry but keep its row. With the existing backoff and
  immediate answers this takes 62 seconds. The closed tab does not come back in
  the current run. The next start shows it again and first tries to reconnect: it
  can find the session, and it warns only once the rule for reconnecting below is
  met.
- Each try to end a session asks about the folder its row names by then, not the
  one it had when the tab closed: another lookup may have found the session
  meanwhile. A row of an earlier run without any folder or socket says nothing
  about where the session is, so a complete list without it does not end the
  retry. It does not count for the one-minute rules either, since a warning about
  it could not be dismissed: the app goes on asking until a list shows the
  session. For a closed tab it waits up to 60 seconds between two lists. A tab
  that is open reconnects like any other: after 50 milliseconds at first, then
  after twice as long each time, up to 2 seconds. Only a session that this run
  opened, and whose start no host answered yet, may be over without a known
  folder: nobody attached to it, so its program never ran.
- Looking for a session that is still in use follows the same rule. The app takes
  the confirmation back before it asks the host for a list, and gives it back when
  the list does not name another folder, also when the tab closes meanwhile. A
  folder where a list shows the session is confirmed once it is written down. When
  that fails, the app tries again while the session stays connected, at first after
  2 seconds and then every 60 seconds at most. All lookups of one session, with
  those that end it, take turns.
- An unconfirmed session being reconnected uses the same three-observation,
  one-minute rule before showing an uncertain-loss warning. Until then it stays
  out of reach and can reconnect if discovered again. Immediate answers reach
  the warning after 61.15 seconds with the reconnect waits. Any failed, partial,
  missing-folder or different-folder answer resets either series; a successful
  connection, a rediscovery or a try given up before its list came also resets
  the reconnect series.
  These observations never prove that a program ended and never authorize a
  stop or forget. The warning says that the program may still run. Only after
  the current view acknowledges it can confirmed cleanup remove the local row.
  That can discard the app's reference to a program still running in another
  folder that could never be saved; the user has been told, and the host's
  `hold-list` in that folder can still find it. A failed cleanup retains the row.
  No new stored field is needed; older apps can read the unchanged row, but may
  continue retrying instead of offering this warning.
- The helper names the socket of a session it just started, and a socket that
  answers belongs to the session. Both confirm the folder of the socket, unless a
  list named another one. The app tries the socket before it takes anything back,
  so a full disk does not keep a running session away.
- An older app wrote no confirmation. When it wrote only the socket of a session,
  the folder of the socket counts until a list names another one. When it also wrote
  a folder, that is confirmed once the session is found again. Until then an empty
  folder proves nothing: the app keeps the record and says that the session may
  still run.
- A local shell keeps `SSH_AUTH_SOCK` of the app that started it. On a host,
  `SSH_CONNECTION` and what belongs to it are removed, since they would name a
  connection that is gone.
- A version from before this decision cannot read a tab with a kept session. It
  leaves the tabs as they are stored and shows an error in their place, and the
  sessions go on unseen. The newer version finds both again. Until then
  `tauminus-guard hold-list` and `hold-stop` reach the sessions.
- A host's "Disabled" mark is kept in memory only. After a restart of the app a
  kept session connects to its host again.
- An unsigned build asks for the keychain once after each update. A locked
  keyring on Linux asks too.
- The holder does not implement the kitty keyboard protocol or `modifyOtherKeys`.
  Neither does the terminal of the app.
- `ESC 8` puts the cursor in the row that `ESC 7` saved, counted from the top of
  the scrollback, and the limit of that decides how far. The models count 10,000
  rows. With another limit for the view, or after a reload that brought back less,
  a program that saves the cursor, scrolls and restores it can be told another row
  than the one shown.
- A row that ended in front of a wide character gets a space there when it is
  painted again. It shows only if the window's width changes later.
- After a reload of the page, new output waits until the scrollback has arrived.
  On a link of 1 MB/s that is about 1 s with 1 MiB and 8.5 s with 8 MiB
  (calculated).
- **Clear scrollback** clears what the page shows. The holder keeps those lines,
  and they come back when the app starts again. A program that clears it, as
  `clear` does in most terminals, clears both.
- The app keeps up to 64 rows above each screen, for a window that grows. That is
  at most 1 MiB per session, and about 0.1 MiB at 80 columns.
- When several sessions start to flood one slow link at the same moment, a key
  can wait about 110 ms (four sessions, 1 MB/s) until their windows have shrunk.

## Alternatives rejected

- **One daemon for all sessions.** One fault ends every session, and an update
  has to move all of them at once.
- **An external multiplexer.** That is what ADR 0052 removed.
- **Keeping sessions inside the app.** They survive a reload of the page and
  nothing else.
- **Handing the connections over in an update.** The app connects again without
  losing anything, so the state that two releases must agree on stays smaller.

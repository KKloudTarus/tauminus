# ADR 0051: Passive observation of agent CLIs in ordinary terminals

- Status: proposed under [#1044](https://github.com/KKloudTarus/tauminus/issues/1044), pending maintainer ratification
- Date: 2026-12-22

## Context

Epic [#1042](https://github.com/KKloudTarus/tauminus/issues/1042) asks that
an agent CLI typed into an ordinary shell (`claude`, then `codex` in the
same PowerShell) shows once in the tab strip, the tree, the flyout and
Agents, and goes away when it exits. Today a local pane runs
`ForegroundWatch` (`apps/desktop/src/features/terminal/foreground.ts`): it
reads the PTY's foreground 800 ms after Enter and again every 3 s while
something runs. On main `bb01295` a fake clock shows it failing seven ways,
recorded in `foreground.test.ts` against the scripts in
`foreground-traces.ts`:

| Scenario | What the legacy watch does |
|---|---|
| Slow start | An idle first read stops detection; the agent never shows |
| Read failure | One failed read drops the mark and stops reading |
| Late read after reset | A read that resolves after the session ended restores a mark |
| Attach | Nothing reads until Enter, so a restored pane shows nothing |
| Run replacement | B starting slowly after A exits is missed |
| Reconnect | A disconnect drops the mark; the reattached session is never read |
| Out-of-order read | A slow read of the old session marks the new one |

The native adapters (#1045, #1051 to #1055), the session wiring (#1046) and
the desktop store and UI (#1047, #1048) are built in parallel. They need one
contract first. This ADR is that contract; it adds no probe, no transport
wiring, no store and no UI.

Observation is passive (epic constraints 1 to 4): no injection, hooks,
wrappers, synthetic input or polling at an idle prompt (the one byte string
written to a terminal is the answer to its own OSC 7501 query); an observed run
supports focus, a seen mark and the explanation of its source only, never
control, grants or automation; no PID, path, argument, environment,
transcript or message reaches IPC or telemetry, and nothing observed is
stored.

## Decision

### Layers

```
native adapters (tauminus-pty, #1045 and later)   implement  ForegroundProbe, Terminator::probe_root   (tauminus-app ports.rs)
the observer (tauminus-app, #1046)                drives     ObservationHub                           (tauminus-app observer.rs)
desktop IPC and store (#1047)                     read       Observations                             (tauminus-app observer.rs)
desktop wire types                                serialize  ObservedAgentView                        (src-tauri observed_agents.rs)
```

Nothing new crosses a layer edge: `tauminus-app` gains a port and a module,
the desktop gains wire types, and no crate gains a dependency.

`ObservationHub` is implemented here rather than in #1046 because it holds
the rules every schedule must keep (generations, exact identity, managed
precedence, ordering) and because the fixtures below are its real output.
It does no I/O and has no timers; the probe schedule, the retries and the
confirmation rule stay with #1046.

### Ownership of a run's binding

| Part | Owner | Lives for |
|---|---|---|
| Host (`HostRef`) | The session's connection layer | The session |
| Connection or server instance (`ConnectionInstance`) | The connection layer, or the server that holds the panes | One connection or server process |
| Session (`SessionId`) | `SessionManager` | The session; never reused |
| Stable pane (`StablePane`), where the transport has one | The transport's adapter | The pane, across reattaches |
| Root (`ProbeRoot`, the shell the PTY started) | The stream's adapter mints it (`Terminator::probe_root`); only its probe resolves it | The session |
| Verified start identity (`ProcessIdentity`) | The probe adapter: lineage, start time and executable | One run |
| Run generation (`RunGeneration`) | The observer (`ObservationHub`) | One epoch of a pane binding |

A run is never joined by label, title, working folder or process id alone.
`ProcessIdentity` pairs a process id with its start time, has no serializer,
and prints as `ProcessIdentity(..)`. `ProbeRoot` is an adapter's registry
key, not a process id: the Windows adapter resolves it to a verified shell
and its descendants, the Linux and macOS adapters to the PTY's foreground
process group.
A stream mints no root when its shell's processes are not this machine's
to read: a non-PTY transport, or a local PTY running `wsl.exe` or an SSH
client. No process is ever inferred for those: their panes stay on the legacy
path, and an agent shows in them only by what it reports (see Runs known by
their reports alone).

### The adapter port

`ForegroundProbe` in `tauminus-app/src/ports.rs`, one per backend:

- `capability()` is `Supported` or `Unsupported(reason)`: `Platform` (no
  native adapter for this OS) or `Remote` (the transport has no trustworthy
  process identity). `Disabled` is reserved for the switch. A capability is
  constant for the probe's life, is registered once per host before its
  sessions attach, and never comes from a read.
- `read(roots)` reads a batch in one pass (on Windows one Toolhelp snapshot
  and parent index for every root) and returns one read per root, in order.
  It blocks; the observer calls it off the async workers and never from the
  terminal pump. The observer merges the probes of panes that fall due close
  together into one call per backend, keeps at most one call in flight and
  applies reads in the order it issued them. So fifty panes that get evidence
  at once cost one pass per probe time, and within one generation no read
  is older than the last one applied.
- `watch_exit(process, callback)` registers an exit wait on a verified
  process. Dropping the returned `ExitWatch` unregisters it and returns only
  once no callback can run (Windows `UnregisterWaitEx` with
  `INVALID_HANDLE_VALUE`); the adapter closes the process handle after that.
  A process already gone returns `Gone`, a verified end. Because the drop
  waits, the callback never blocks or takes a lock: it only signals the
  observer without waiting. The wait fires once and nothing polls an idle
  prompt, so the signal must never be lost: the callback sets its watch's
  own flag and wakes the observer, which collects every set flag. A bounded
  queue whose `try_send` can fail is not enough. The observer never drops a
  watch inside
  a hub batch, under a lock a callback could need, or from inside a
  callback. The fake's watch waits for a running callback too, so a test
  catches a violation.

A read has six states:

| State | Meaning | Observer |
|---|---|---|
| `NoForeground` | The shell waits at its prompt with no stopped job in its session | A verified end of the pane's run |
| `OtherProcess` | Something runs that is no verified agent: a helper, a generic interpreter, an ambiguous job, a same-name executable | Binds nothing and never ends a run: an agent's own tools run in front of it. If the shell came back to its prompt since the last read that found the run, the program is not the agent's, and the run turns stale |
| `Candidate` | A known CLI with a verified identity | Binds a run under its confirmation rule |
| `OneShot` | A known CLI with a verified identity running a one-shot command from its slot (`claude -p`, `codex exec`, `--version`) | As `OtherProcess` for a pane with a run; the product's badge on a pane without one |
| `Unavailable(reason)` | Could not look: access denied, root unknown, disconnected, suspended (including a stopped job) | Keeps the run, stale; retries |
| `Failed(failure)` | The system call failed: snapshot or identity query | As `Unavailable`, counted as an error |

Only `NoForeground`, a verified exit or a candidate with another identity
ends a run. Reasons and failures are enums with no system text. A transient read never
makes a backend unsupported, and disconnect or suspension is never an exit.

A stopped job is a suspension. On Linux or macOS, Ctrl+Z in an agent
returns the shell to its prompt while the agent process stays alive. When a
job in the root's session is stopped, the adapter reports
`Unavailable(Suspended)`, not `NoForeground`: the run stays, stale, and
`fg` brings back the same process under the same observation id, unless
another run has replaced it in the pane meanwhile. The
agent's exit wait is unaffected, so a real exit, stopped or not, still ends
the run. The prompt can come while a read is under way that looked before the
agent stopped. A read that finds the run then does not end the reading: the
prompt counts as if it came after that read. A prompt in output that the app
missed is not known. An agent that stopped there still shows as running behind
another program, until the next prompt.

`CliId` is opaque and shaped (lowercase letters, digits and inner hyphens,
at most 32 bytes). An adapter makes one only from the catalog id of the
product it verified, never from a process name or anything else it read.
The product catalog (`tauminus_domain::agent_product`, #1056) owns the
ids: an adapter takes `AgentProduct::id` of the product it verified, and a
test holds every catalog id to the `CliId` shape.

### Runs and generations

`ObservationHub` keeps, per claimed pane, its binding, its current
generation and at most one run. A run is one verified process in one pane;
its `ObservationId` lasts while that process stays in the pane, across
stale periods and a rebind to the same server. The producer changes runs
inside `ObservationHub::batch`:

| Producer call | When | Effect |
|---|---|---|
| `report(session, generation, process, status)` | A confirmed candidate, or new activity | Starts or updates the run |
| `status_report(session, generation, process, report, stamp)` | A change of the pane's OSC 7501 records | Sets the run's activity (see Activity of an observed run) |
| `status_gap(session, generation, process)` | Changes of the records were lost | A turn end after it counts as a new result |
| `mark_stale(session, generation)` | A transient read failure, a failed exit registration, a disconnect, another program in front after a prompt | The run stays, stale |
| `mark_fresh(session, generation, process)` | A read verified a stale run's process again, after a read failure, a failed exit registration or a reconnect | Only the stale flag changes; another process is refused (`IdentityChanged`) |
| `advance(session, generation)` | A reset, a run replacement, a verified prompt return | Removes the run; new generation |
| `exited(session, generation, process)` | An exit wait fired, or a read verified the end | As `advance`, if that process is the run or the pane has none yet |
| `rebind(session, to)` | A reconnect gives the pane a new session on the same host, within the reconnect window | New generation; keeps the run, stale, only on the same stable pane of the same instance |
| `mark_managed(session)` | A claimed session is taken over by a managed agent | Removes the run; refuses every later report |
| `end(session)` | The session ended | Drops the pane, its claim and its run |

Generations come from one counter and only grow. Every call that names a
generation is refused under an older one (`StaleGeneration`), so a late
read, timer, exit callback or activity report cannot end or bring back a
run. An exit before a run is bound advances the generation too, so a read
of a candidate issued before it exited cannot bind the dead process. A
report for another process in the same generation is refused
(`IdentityChanged`): replacing a run takes `advance` first. Only a stable
pane on the same server proves a new session reaches the same process
tree, so a rebind between plain PTY sessions, to another pane or to a new
instance removes the run. A rebind to another host (`OtherHost`), onto a
session already claimed (`SessionTaken`) or onto one with no probe root
(`Unobservable`) is refused. A batch publishes when it is
dropped, also when the producer panics inside it, so the published rows
never disagree with the runs.

### The snapshot and subscription port

`Observations` is the consumer's port: `capability(host)`,
`detector(session)`, `subscribe()` and `snapshot()` read, and `seen(id, serial)`
takes a seen mark, the one thing a consumer writes.

1. Subscribe, then take a snapshot. Its watermark is the number of the last
   change it includes.
2. Changes are numbered from 1 with no holes. Drop a change at or below the
   watermark; apply the next.
3. A batch is coalesced before numbering: each run yields at most one
   change, and none if its row ends as it began. Removals come before
   upserts, so a pane never shows two runs.
4. A revision counts the upserts of one observation id, from 1. An upsert
   whose revision is not above the row's is ignored.
5. Each subscriber has a bounded queue (256 changes). The producer never
   waits. A subscriber that falls behind gets a gap; a change numbered above
   the watermark plus one means the same. Either way it loads a new
   snapshot.
6. Dropping the stream unsubscribes; a cancelled wait loses no change.

`ObservationMirror` is the reference consumer the desktop store follows.
`observer::fake` holds a fake probe, a fake producer that drives the hub as
the observer will, and a fake consumer.

### Managed precedence

A managed agent (a New Agent launch, ADR 0036) keeps its own status path,
controls and evidence precedence. The match is exact: the same session.
The attach path knows a session is managed before its id exists, so it
claims it `Managed` from the start (`PaneAttach::managed`), and such a pane
never has a run. A later takeover of a claimed pane uses `mark_managed`,
which removes an observed run in the same batch; every later report for
that session is refused, and its claim reads `Managed`. A mark for a
session with no claim is ignored, so none outlives its session. An
observation id is not an `AgentKeyView`: it reaches no managed action,
control, cancel, send, grant or YOLO setting.

### Wire view

`ObservedAgentView` (`apps/desktop/src-tauri/src/observed_agents.rs`) has
exactly these keys, checked by a serialization test against an allowlist:

| Key | Type |
|---|---|
| `observationId` | Opaque string |
| `sessionId` | The pane's `SessionHandle` |
| `generation` | Number |
| `startOrder` | Immutable chronological string, compared lexically |
| `cliId` | The catalog id |
| `activity` | `ActivityView` |
| `inputKind`, `result`, `source` | As on managed rows, or `null` |
| `rule` | Nullable rule reference: `ObservedRuleView` with its id and version |
| `resultSerial` | The turn-end serial, as decimal text |
| `unseen` | Boolean: a result, not Cancelled, this device has not shown |
| `stale` | Boolean |
| `revision` | Number |

`ObservedAgentChangeView` (`upsert` with a row, `removed` with an id,
`badge` with a session and a catalog id or `null`) and
`ObservedAgentSnapshotView` (watermark, rows and badges) carry the stream.
`ObserverCapabilityView` and `PaneDetectorView` carry capability and claims;
an unsupported backend appears there, never as a row. The views are
desktop-local: not synced, not sent to a paired phone, not stored.

### Badges

A badge marks a pane where a verified product runs without a row. The
passive observer records one when two reads confirm a candidate but the run
has no interactive evidence (see Limits), with
`Batch::recognize(session, generation, cli)`; a later read of the prompt or
another program clears it with `None`. A
badge is not a run: it has no observation id, activity, revision or row,
so it reaches no list, control, grant or notification, and nothing can
start an observed session from it. A pane shows a run or a badge, never
both: `recognize` is refused with `Rejected::HasRun` while the pane has a
run, a report replaces the badge with the run, and `advance`, `rebind` and
the session's end drop it. Badges share the change numbering; a batch
publishes removals, then badges, then upserts.

### Commands

Six desktop commands serve the views (#1047, #1182):

| Command | Returns |
|---|---|
| `observed_agents_watch(onEvent)` | A subscription id; `ObservedAgentEventView` events follow on the channel |
| `observed_agents_snapshot()` | `ObservedAgentSnapshotView` |
| `observed_agents_release(subscription)` | Nothing; ends that subscription |
| `observed_agents_capability(host)` | `ObserverCapabilityView` for a host, `null` for This computer |
| `observed_agents_detector(session)` | `PaneDetectorView`, or `null` for a session with no claim |
| `observed_agent_seen(observationId, serial)` | Nothing; marks the result seen (see Results, seen marks and notices) |

`watch` subscribes before it returns, so a snapshot taken after it misses
nothing the channel will not send. Each wake of the forwarding task sends
what waits, up to the stream's capacity, as one `changes` event; a lagged
stream or a change that cannot be converted sends `gap`. A window holds at
most eight subscriptions, and a page reload ends them all. The production
build composes the hub with `ObserverMode::Passive` (#1046): local panes on
Windows, Linux and macOS (#1052) are claimed by the observer, and a host
whose probe is unsupported claims its panes `legacy` with `platform` and
follows their reports. With `Legacy` every claim reads `legacy` with
`disabled`.

### Desktop store and pane ownership

`ObservedAgentsStore` (`features/agents/observed-store.ts`) follows
`ObservationMirror`: it subscribes, then loads a snapshot; buffers the
changes that arrive meanwhile and reconciles them against the watermark;
drops older revisions, a generation its pane has left (also after the
run's removal) and duplicates; and loads one snapshot again, single-flight,
on a gap, a hole in the numbers, a reconnect or more than 1024 buffered
changes. Its read state (`live`, `loading`, `failed`, `off`) is apart from
the capability and from the rows: a failed read keeps the last rows and
reads again at the next change the backend sends. It sets no timer and
keeps nothing past the page.

`TerminalController` asks the store which detector owns a local pane once
its session is open, and caches the capability so a disabled switch costs
one IPC call per window. Until the answer arrives the legacy watch waits:
a submit meanwhile is held and pokes it only if the answer is `legacy`, so
no two detectors read one pane. `observer` disposes the pane's `ForegroundWatch` and reads the store's run
or badge; `managed` stops both; `legacy` keeps the watch. When the store
stops (a rollback), every observer-owned pane drops its observed state and
starts one legacy watch again; a claim answered after the store stopped
counts as `legacy`, so a submit held meanwhile pokes that watch once. While
the store's subscription has failed it answers `legacy` for every pane, as
no stream would mark one.

`apps/desktop/src/ipc/observed-agent-fixtures.ts` is generated from the fake
producer's scenarios through these views (run replacement, stale state,
managed takeover, reconnect, and a badge). `cargo xtask bindings` regenerates it with the
bindings, and CI fails when either is stale.

### One switch and one detector per pane

`ObserverMode` is the one internal composition switch: a constant in the
desktop's composition root, never a user setting. The backend claims each
pane in the session's attach path (`ObservationHub::claim`), before the
session's handle reaches the view; the view reads the claim with
`observed_agents_detector`.
The claim takes the pane's binding, the stream's probe root and whether
the session is managed (`PaneAttach`):

- `observer`: the observer owns the pane; the view starts no
  `ForegroundWatch`.
- `legacy` with a reason: the switch is off (`disabled`), the backend is
  unsupported (`platform`, `remote`), or the stream has no probe root
  (`remote`: the shell's processes are outside this machine's process tree
  as the observer can read it, as for a serial line or a WSL shell); the
  view keeps today's behaviour. The hub holds no row for the pane, except
  one its reports alone make (see Runs known by their reports alone).
- `managed`: the managed path owns and marks the pane; the view starts
  neither.

The hub records every claim until the session ends, so a pane never moves
from the legacy path to the observer while it lives, even when its backend
registers later. The only move is to `managed`, which removes the observed
run. Because claiming happens in the attach path, no claim can arrive
after its session ended. `release` runs at every session end, whatever the
claim was, and forgets the claim, the run and any managed mark; the
producer drops its exit wait first. For a dropped connection the end is
when its reconnect window passes.

A run survives a reconnect only through `rebind`, which needs the old
session still claimed. A session ends when its stream ends, so the end path
of a session whose connection dropped (not one the user closed) marks its
run stale and holds the claim for a bounded reconnect window, which #1046
chooses. Within it the attach path calls `rebind` for the new session
instead of `claim`; after it the end path calls `release`. When `rebind`
is refused, the attach path releases the old session if it has not and
claims the new one, so every attached session has a claim.

Rolling back is starting with `ObserverMode::Legacy`: every claim reads
`legacy` with `disabled`, nothing is recorded, no exit wait is registered,
no row exists, and every pane uses today's foreground path. Sessions,
settings and grants are untouched, since the observer never writes them.

### Limits

On Linux the probe reads the terminal's foreground process group. PowerShell
has no job control, so what `pwsh` runs stays in the shell's own group; there
the probe reads the processes in that group below the shell instead (#1152).
As on Windows, an agent beside a background job of that shell (`&`,
`Start-Job` or a program in a `Start-ThreadJob`) then reads as another process
and gets no new row. So does an agent inside a `&` or `Start-Job` job, which
runs below a `pwsh -s` host. `Start-ThreadJob` has no such host, so an agent
in one reads as in front and can get the badge.

The observer reads only after evidence: an attach, a reconnect, an accepted
submit, an OSC 133 boundary, a fresh interactive mode change or a change in
the pane's OSC 7501 records, within a bounded window (the epic proposes
probes at 150, 550, 1300 and 2000 ms).
It never polls an idle prompt. A CLI that starts silently after the window,
with no new evidence, is missed until the next interaction in that pane.
The scripts in `foreground-traces.ts` allow for this: each start appears
within 2 s of its evidence and must show within 3 s.

A row also needs the run's own interactive evidence: a mode the program
turns on after the submit, or an OSC 7501 record naming the product a read
found. Such a report, as a CLI sends with its trust question, starts the
check and is the evidence before any mode changes; the process must be
confirmed all the same. A CLI that opens with a plain line prompt and
reports nothing, as a first-run question or a sign-in start, gives neither.
The observer lab met
this on Windows with Hermes, Goose, Cline, Amp, Cursor CLI and Kiro CLI on
a machine where they were not set up (`docs/testing/agents/`). Such a run,
confirmed by two reads, gets the product's badge (#1145): the tab shows
the product, the Agents list shows nothing, and nothing is granted. When
its own screen starts and turns a mode on, the run is found and replaces
the badge; a read that finds the prompt or another program in front takes
the badge away. A one-shot run (`claude -p`) gets the badge at its first
`OneShot` read, while it runs. A badge has no exit wait, and a shell
without marks says nothing when its program ends, so a pane with a badge
is read again every 2 s, on a grid every such pane shares, until a read
takes the badge away; reads that fail retry as usual and then wait for
evidence. Another product found in front takes the badge away too. A
product's one-shot command below an agent, as an MCP server it starts, is
that agent's tool and part of its run. Badges come from the reads
after a submit, so a CLI whose first screen appears after the last planned
probe (2 s), as a start delayed by a command before it, gets none: the lab
badged 18 of 18 plain starts of the six CLIs above and none of the 18 starts
delayed by 2.5 s.

An agent may go on in a kept shell while the app is away (ADR 0053). When the
app attaches again, the modes in the holder's picture of the terminal are the
run's interactive evidence, and so is a record in the picture that names the
agent (see Activity of an observed run). Without such a record the agent has
only the badge, until it next turns a mode on, in two cases: it turned on the
keyboard protocol alone, which the holder does not keep, or a line was entered
before the first read after the picture. When the picture makes up for output
the app missed, a line entered before the gap counts as well, because the shell
may have read it after the picture was taken. When another agent is found in the place of the listed one,
the modes in that picture count as the new one's, with the same two exceptions.
A read that is under way when a picture comes is dropped, as it may have found
the agent from before. The listed run and its exit wait stay until the next read.
If the word that the listed agent ended comes before that read, the picture still
counts for the agent that is read next.

Panes share one bounded queue for their evidence, and the terminal never waits
for it. A picture, and whatever finds no room, waits beside the queue and wakes
the observer: for each pane the latest resync, one notice that its records
changed, and the changes that returns to the prompt cleared from them, for up to
eight ended commands in order. When more end, the first seven stay, and the
latest takes the last place with a gap before its changes. So nothing depends
on the pane having more to say. The observer takes all that has come
before a read decides on a run. A resync stands for all older evidence of
its pane, also for what is still queued. It says when the shell last came back
to its prompt, so an agent that was stopped there turns stale behind the next
program, however full the queue was. A line that found no room voids the
modes from before it, unless the shell said that a command reads it. An agent
that Enter was sent to just then may have only its badge until it next turns a
mode on.

Two scenarios test a late read: "late read after reset" and "out-of-order
read". Each slows the read that would confirm the agent under the epic's
proposed schedule (probes at 150, 550, 1300 and 2000 ms, and its two-sample
rule: two reads of one identity at least 300 ms apart), plus the legacy read
800 ms after a submit. That read is still in flight at the reset or the
replacement, and a checkpoint just after it resolves expects no mark
(2050 ms; 2300 and 2600 ms), so an observer that applies a stale result
fails. `foreground-traces.test.ts` replays both on that schedule, with and
without dropping stale reads. The replay models the schedule with a new
submit or attach cancelling the previous burst's probes that have not run
yet, keeping a pending confirming read; `RunTracker` instead defers a
submit until the window's last planned probe. Both put the confirming read
inside the slow windows (910 and 1000 ms after the attach).
The epic lets #1046 revise the schedule or the rule on evidence, including
the interactive evidence it asks for and what an attach may use; a change
that does so moves the slow windows and those checkpoints in the same pull
request, with the reason.

### Runs known by their reports alone

A CLI typed into an SSH terminal, a WSL shell or a terminal whose local
adapter has no usable process probe runs where no process can be read
(#1184). On local macOS the adapter reads processes where it can (#1052);
those panes are claimed by the observer. Report-only tracking is selected
at attach when the probe root is absent or the backend is unsupported. A
later process-read failure leaves the pane observer-owned; a report alone
cannot identify its CLI before a process is bound. For a report-only pane
the report is the only evidence, so it makes the row. This is still only on this computer: the
reports come out of the terminal's own output, and nothing is installed or
asked on the host.

The session path picks the kind at attach. An SSH session, and a local one
whose stream minted no probe root or whose backend is unsupported, is claimed
with `claim_reports`. The adapter gives no root to `wsl.exe`, Windows'
`bash.exe`, a distro's launcher and transport clients, so a WSL shell is told
from another local shell by that alone. Telnet, serial and Mosh panes are not
followed. A pane is one kind for life: a run with a confirmed process and a
report-only run never replace each other in it. The view is told the `legacy`
claim and keeps the path it had.

| Producer call | When | Effect |
|---|---|---|
| `followed_report(session, generation, report, stamp, painted)` | A change of the pane's records | An `app` naming a catalog product opens a run; the same product continues it; another replaces it under a new generation |
| `followed_gap(session, generation)` | Changes of the records were lost | A turn end after it counts as a new result |
| `mark_stale(session, generation)` | The held session's host cannot be reached | The run stays, marked last known, and counts nowhere |
| `reports_back(session, generation)` | The same session is reached again | The same row is current |
| `advance(session, generation)` | 3 s after a `clear` with no report since, or a return to the prompt | Removes the run |

A `clear` makes the activity Unknown. Claude Code sends one after its trust
question and `idle` 1.6 s later, so the run ends only 3 s after it
(`CLEAR_ENDS_MS`), on a timer that no process read holds back and that stands
still while the connection is down. A return to the prompt (OSC 133 `D` or
primary `A`) ends the run at once. A new SSH shell is a new session and so a
new row; an ended session loses its row. No probe, exit wait or screen reader
runs for such a pane. A report a holder paints on reattach changes a run only
where it differs, and a run it opens starts with its result seen, so it
announces no result twice. The app's own launches over SSH are claimed
`Managed` and never get a second row. Such a pane takes no room in the shared
queue: what it says waits beside it, as whatever finds no room there does, with
one report notice at most, and the records keep a bounded number of changes. So
a flood of reports grows nothing and leaves the queue to other panes, and a
return to the prompt is taken after what the ended command left and before what
the next one said.

The app answers the OSC 7501 query over SSH as it does locally. A held
session's holder answers for its own, and nothing is written to Telnet, serial
or Mosh.

**Known limit.** Without a readable process, any program that prints a valid
report can create a row, such as a file printed with `cat`. It can add a wrong
row and one notice for each cooldown, and hold back or let through automatic
input in that pane (ADR 0038). It sends nothing and starts nothing, and it opens
no gate of an agent Tauminus started. The wrong row goes at the next prompt when shell integration
is on, otherwise when the pane closes.

### Evidence slots

What tells one product's interactive run from everything else that shares
its process lives in that product's own slot (#1061):
`crates/tauminus-domain/src/agent_product/evidence/<id>.rs`, named by the
catalog's stable id. A slot holds:
- the one-shot arguments taken from the product's own `--help`, with the
  version they come from;
- a native binary whose version resource names the product and its vendor,
  where an install has no catalog path;
- what Node running one of its scripts is: the session, or a launcher whose
  native child is the session;
- its fixtures, one or more for each shared check;
- its measured results, per operating system.

The domain's build script collects the directory, so an adapter change adds
or edits one file and never a table another change also edits. A process
adapter reads only the slots: Windows inspects the images the slots name
and matches the signers they list, with no product named in its code.

A product with a `Presence` is observed. One without it keeps the
badge-only fallback when it has a foreground key, and shows nothing
otherwise. Each of the eight foreground ids takes exactly one of those
routes, so no product gets a second detector or a second indicator.

Every observed slot covers the same eleven checks, or says why one cannot
apply: interactive entry, wrapper and child, missing version, same-name
program, generic interpreter, help or version, long one-shot, background
job, helper, copied output, and verified exit. Each process adapter runs
every slot's fixtures through its own walk. A new adapter
runs the same cases against its own fake process tree, and a new product
brings its cases with its slot.

`docs/agent-results.md` is assembled from the slots by `cargo xtask
bindings` and checked like the bindings. Inventory, presence and activity
are recorded separately, and each outcome is a native pass, fixtures only,
failed, blocked or unsupported, with its reason.

### Activity of an observed run

An observed run starts with Unknown activity, and two kinds of evidence can
change it: an OSC 7501 report the pane's output carries, naming the run's
product in `app` (#1049, #1181), and the screen rules (#1183, below). The session keeps the reports as the records
of ADR 0037: the root record, and the children that wait for the user. The
producer hands each change of them, in order, to
`status_report(session, generation, process, report, stamp)`, which runs it
through the status machine of ADR 0037, so report numbering, precedence and
the `clear` release hold as for a managed launch, and a request's kind and a
turn's result stay apart from its activity.

A report from a pane with a probe root and no confirmed process starts the
check and waits in the records, and no row of such a pane ever comes from a
report alone. A record naming the
product a read found is also the interactive evidence that binds it, so a CLI
that asks before it turns any mode on is found. Binding comes first and the
waiting changes are applied in the same batch, so the row starts at what the
CLI said. The reports go when the prompt returns (OSC 133 `D` or primary `A`),
the process exits or another replaces it. A run of the command that ended at
the prompt still hears what waited, such as its `done`, and takes no later
command's reports. Lost evidence loses no report, since the records hold them. A
read that finds nothing in front drops the reports that came before it was
issued and keeps the later ones: a new CLI keeps what it said while the read
was out, and a report a command printed, in a shell without marks, does not
become the state of a CLI started afterwards.
While a run is bound, another product's reports do not reach its records.
They wait aside, and so does a holder's picture, which may be of a program
that took the run's place: one program's records at the most. A read issued
after them that finds the run still in front drops them, as the end of the
command does. Once the run's process is gone they become the pane's records
and wait for a process of that product to be confirmed, so a successor that
asked once shows Needs input without asking again. `status_report`
also refuses a change under a generation the pane has left, for another
process or naming another product or none (`Unbound`), except the release
(`state=clear` with no `app`), which Codex 0.180.0 sends when it exits: a
release can only make the activity Unknown.

Nothing else sets it. A hook needs the launch key an observed run never has.
OSC 9, OSC 777, BEL, output volume, process presence and exit codes prove no
work and no result. The app answers the OSC
7501 query (ADR 0037, amended by #1181), which Claude Code needs before it
reports anything.

The sixteen expansion products (#1062 to #1077) needed three more things a
slot can say, each still read from the product's own `--help`:
- **Launchers.** A file name, such as `aider.exe` from uv or pipx, that
  starts the run as its child and stays its parent. An adapter looks below a
  launcher and proves nothing by it: Aider is its environment's
  `uv\tools\aider-chat\Scripts\python.exe`, a catalog entry point.
- **One-shot values.** A flag that is one-shot only with some values, as
  `--mode json` or `--mode rpc` beside an interactive `--mode text`.
- **Positional prompts.** Qwen Code answers a prompt given as its first
  argument and exits unless `-i` asks for the session. Every other product
  seeds its session with one.
- **Linux process evidence** (#1130). A Linux process whose executable is at
  no catalog path says less: omp, goose and Kiro sit in `~/.local/bin`, which
  other programs share, and Hermes and Aider run as Python. A slot names what
  the adapter must see beside the file name: a file of the product's own the
  process keeps open (`/proc/<pid>/fd`, by path; no file is opened), the
  console script Python runs, links followed, in an environment made for that
  package alone, or, for Hermes, its installer's own Python running the
  installer's inline launcher. A binary without its file open yet is another
  program, and a later probe of the burst reads it again.

Windows paths ignore case, so the Windows adapter matches entry points with
ASCII case folded; Linux and macOS keep case, and macOS reports a path as
the file is named on disk. A product's own children of the same
product, as Gemini CLI restarting Node with more memory or Oh My Pi's
supervised worker, are part of its run: Windows stops at the first agent it
meets, and Linux and macOS count only the outermost agent of a product.

### macOS

macOS runs the Linux rules (`foreground/group.rs`) over its own calls
(`foreground/libproc.rs`, #1052):

- **Processes** come from `sysctl(KERN_PROC)`. libproc refuses another
  user's process, so a `sudo` or `top` beside an agent would be left out and
  the agent taken as alone in front. The record's size and offsets are
  constants, the same on Apple silicon and Intel, and a test compares them
  with libproc's answer.
- **Identity** is the pid with its start time in microseconds. `exec` keeps
  both, as on Linux.
- **The executable** comes from `proc_pidpath`, which has no answer once
  the file is gone, as after `npm update` or `brew upgrade` under a running
  agent. The adapter keeps the path it read before, also
  while npm renames the folder to delete it, until the process runs another
  program: the kernel still has the path that one was started by. A file
  gone before the first read is a failed read, never an exit.
- **A parent may read as younger than its child**: start times are the
  clock's, which can be set back. So macOS does not take that for a reused
  id, as Linux does; its list comes from one call, too short for an id to
  come round again.
- **An exit wait** is `EVFILT_PROC` with `NOTE_EXIT` on a kqueue, checked
  against the start time after it is registered. It fires at the exit,
  before the parent reaps. A user event on the same kqueue ends it: a pipe
  could be inherited by a program started at that moment, and the drop would
  then wait for that program. A wait that breaks later is no exit: the run
  turns stale, and the next read asks for a new wait, whatever is in front.
  Linux does the same.
- **A session that cannot be read** is no exit either. Only a missing record, a
  zombie or another start time is, on Linux too.

A program in a Homebrew keg or cask is its product when the catalog names
that formula or cask, the prefix is one Homebrew uses and the file is the
product's command (`agent_inventory::homebrew_program`): the inventory's
rule, read for a running program on macOS and Linux alike. It holds for a
script of that name that Python runs too, as the `aider` and `hermes-agent`
formulas have in their kegs. The command of the `cursor-cli` cask is a shell
script that execs the Node beside it, so Cursor CLI is told by that Node and the
script it runs, each at its own path in the cask
(`agent_inventory::homebrew_file`). Before the script operand, only the
launcher's valueless `--disable-sigusr1` and `--use-system-ca` switches are
accepted. Evaluation, report options and `--check` are rejected by this
recognition rule, even with the cask's own Node. This restriction is local
to the Homebrew launcher.

The inventory checks each Homebrew target against the product's commands or
catalog entry points before confirming it or grouping it by package. A link
to `litellm`, `hermes-acp` or the cask's Node stays unconfirmed, including
beside a real command. Cursor's `agent` and `cursor-agent` links to the same
launcher remain one install. A version folder must be a nonempty component
other than `.` or `..`.

Hermes's formula used separate numbering through `0.22.4_1`, measured on
2026-12-28. Homebrew switched to upstream `1.1.2` with `version_scheme 1` on
2026-12-29. Inventory still leaves the product version unknown for this
formula so old `0.22.4` kegs are not reported as Hermes product versions.

Installed another way than with Homebrew, the same products are found on macOS as
on Linux (#1175). Oh My Pi, Goose and Kiro CLI are told by a file they keep open
there too, among the 256 lowest descriptors, Aider by the script its Python runs
and Hermes by the code its own Python starts with. Homebrew's and python.org's
Python runs on as the `Python.app` inside its framework, which counts as Python.
The npm packages of Copilot CLI and Cline start a macOS binary of their own,
which the catalog names. Cursor CLI is found on macOS alone: it runs its
release's `index.js` on the Node beside it, and Linux does not tell the program
of its process.

Not found on macOS: Pi, which retitles itself, and Oh My Pi's npm package, which
runs under Bun, both as on Linux. The `aider` and `hermes-agent` formulas and the
`cursor-cli` cask were measured on macOS alone, not with Homebrew on Linux.

A one-shot command counts behind options too (#1154): the options a slot
lists as taking a value are skipped with it, and one not listed is read with
and without a value, where a command found either way makes the run one-shot.
A prompt that Cline or Qwen Code answers counts only as the first argument,
since behind an unlisted option it cannot be told from a value.

On Windows an unverified program with a product's file name may be a shim,
as Scoop's is. The walk looks below it for that product only, and reads
another process when it finds none. Bun is not walked, and the process trees
of real Scoop, Volta and Bun shims were not checked.

`Start-Process claude` leaves the agent a child of the pane's shell with its
screen in another window. The walk skips a child whose console is hosted by
another process than the shell's
(`NtQueryInformationProcess(ProcessConsoleHostProcess)`). The host of a
PowerShell background job (`Start-Job`, `&`) is skipped the same way, with
what runs in it: it has a hidden console of its own, as measured with
PowerShell 7.7.1 and Windows PowerShell 5.1. Limits: a child with no console,
as a graphical program has, or whose console cannot be read is still taken as
the pane's. So is a program run by `Start-ThreadJob`, which has no host: it
is a direct child of the shell on the shell's console.

#### The screen of an observed run

Amended 2026-12-26 by [#1183](https://github.com/KKloudTarus/tauminus/issues/1183).
The screen rules of ADR 0037 read the screen of a bound run, so that a CLI
with no status reports shows a status. Only a confirmed interactive run is
read: a badge, and so every one-shot command, is not.

When Gemini CLI asks about folder trust, its selected choice identifies a
permission request. Its restart message then sets Starting. Neither step
starts a turn, so reaching the first prompt produces no Done notice.

The producer asks the session for a reader when a run is bound. The session's
pump makes it between two batches of output, from a checkpoint of its screen
model (size, what draws the screen, and the title and progress the running
command set), so the reader hears every byte after the checkpoint and none
before it. The checkpoint does not pass through the reader's bounded queue,
and no report in old output is read as new. A reader goes with its run, its
generation and its pane. One that lost output, or whose holder drew another
screen, is replaced from a new checkpoint after 1 s. While a holder paints, the
reader decides nothing and none is made, since half a picture is no screen; the
same picture again leaves the reader as it was.

From a return of the shell to its prompt until a read finds the run in front
again, the reader decides nothing and nothing it says counts: another program
may be writing. A read that finds the job stopped at the prompt is such a
return, also in a shell that sends no marks. A read that finds the run lets it
go on, with its waits counted from where they started. A run that is stale
then, as when it was stopped there, has no reader until a read finds it in
front.

An OSC 133 output mark starts a fresh title and progress record. Without
marks, submitting a line starts that record, even if the reader starts before
the command prints anything. The terminal view keeps its last title.

There is no reader while the run's records hold an OSC 7501 report, and what
the screen said before goes with the first report. For 1 s after a `clear`
(`CLEAR_READ_MS`) there is none either: Claude Code sends one on its way out and
takes its own screen away, so a question answered before it would show as open
until its exit is heard. A `clear` with no report to
release changes nothing, the reader included. A row the screen set names
its rule and the rule set's version, and no text of the screen reaches a row,
IPC or a log. The 3 s without any match that mean Idle are in ADR 0037.

### Results, seen marks and notices (#1182)

A run counts its turn ends in a **result serial**, the status machine's, and
keeps the serial this device last showed, its **seen mark**. `seen(id, serial)`
takes only the serial on show: an older or a later one changes nothing. Both
are part of what makes a row differ from the one published, so a change of the
mark alone reaches the view. Both stay with the run through a rebind. Seen
marks live in memory only, so after a restart of the app a held terminal's
painted `done` shows as Done, not opened yet. What the first picture of a
terminal from before this run shows is old news, and no notice tells it: a
result, an open question or one asked by the screen it paints. Only a change
after that picture is told. A run known by its reports alone is the exception:
one a painted report opens starts with its result seen (see Runs known by their
reports alone).

A run reads as a managed agent does: one table of spec 9.2 gives its word, and
it counts in the attention count. It also notifies as one (spec 17): Needs
input and Failed at once, Done after 1.5 s if still unseen, with one gate, the
same cooldowns and the same settings. The gate names a run by its pane's
session, which the view reports for the selected pane, so a run found in the
pane the user looks at raises nothing. Runs read in a new snapshot, at the
start or after a gap, raise nothing. A click on a notice focuses the run's
pane while that observation id still holds it, and otherwise nothing.

### WSL

New tab's Windows launcher lists installed user distributions by reading the
user's WSL registration; it does not execute `wsl.exe` to discover them.
Choosing a distribution starts `wsl.exe --distribution <name>`, with the
verified name as one argument. This stream has no process probe root and
uses the report-only path described above from its first attach. The holder
persists `HeldNote.reports_only`, so reattaching after an app restart does
not promote that stream to process tracking. Older notes without this field
keep their previous behavior. Listing distributions is a launcher operation;
the observer still never lists, wakes or starts a distribution.

A WSL pane has no process tracking, with `Remote` (#1053). On Windows the only
process this machine can read for it is the launcher: `wsl.exe`, the
`bash.exe` Windows ships (in a system folder, as an app execution alias, or
found by `PATH` under its bare name), or a distro's launcher such as
`ubuntu.exe`. A Linux run's identity lives in the distro's own process
tree. Reading it would need a reader inside the distro, and the observer
never invokes WSL, wakes or lists a distro, or deploys a helper. A Windows
pid, a distro's name or the launcher's arguments are never evidence for a
Linux run.

So the local adapter mints no probe root for a shell that starts WSL, and
the hub claims its pane for the legacy path with `Remote`. Typed inside a
PowerShell or cmd pane, `wsl` is another process in front: the walk checks
only that it is alive and never opens its arguments or anything below it,
including a Windows binary started through interop. A managed launch into
WSL keeps its managed claim. Supporting WSL needs a backend that holds an
authenticated distro instance with a Linux PTY and a verified foreground
identity there, scoped by host, distro instance, session, pane and
generation. That backend would declare its own capability.

### SSH

Probing an SSH pane is unsupported, with `Remote` (#1054). A shell channel
carries bytes, a PTY size and an exit status, and nothing about which process
holds its foreground. The remote pid, the host's name, prompt text,
titles and OSC marks all come from the remote side, and any program can
print them. Learning the foreground process would take a reader on the
host: an extra channel, an `exec` or a helper. The observer does none of
these.

So an SSH stream mints no probe root, and no saved host registers an
observer backend: no SSH pane is probed. The view gets the legacy claim,
and a row comes only from the pane's reports (see Runs known by their
reports alone). No second channel on the same connection or equal pid
elsewhere moves a run to or from it. A disconnect is not taken as proof that
the run exited. A managed launch over SSH keeps its managed claim.
`tauminus-ssh/tests/observer_requests.rs` records every request an in-process
server receives while two shells on one connection print a spoofed title,
prompt marks and an agent's name. The server gets the session, PTY and shell
requests, and the window changes the user made. There is no `exec`, no
subsystem and no extra channel. Probing over SSH needs a host backend with a
verified foreground identity tied to host, connection instance, channel, PTY,
pane and generation. That backend would declare its own capability. A local
`ssh.exe` pane gets no root either.

## Consequences

- #1045 and the other native adapters implement `ForegroundProbe` and
  `Terminator::probe_root`, and can be tested against the fake's batch and
  exit-wait semantics.
- #1046 wraps `ObservationHub` with the probe schedule and session
  lifecycle: the 250, 1000 and 3000 ms retries, the two-sample confirmation
  rule, read merging, and claim, rebind and release in the attach and end
  paths. It tests the same scenarios as `foreground-traces.ts` in Rust.
  It claims local panes only: a remote session keeps the legacy path, so
  `rebind` and the reconnect window wait for the remote producer.
- #1047 adds the commands that carry these views, a store that follows
  `ObservationMirror`, and retires `ForegroundWatch` for panes claimed by
  the observer. Replaying `foreground-traces.ts` needs the probe schedule,
  which lives in Rust, so its checkpoints are met there: the tracker's
  tests replay each scenario (slow start, read failure, late read after a
  reset, attach, replacement, reconnect, out-of-order read) against the
  hub the store mirrors, the task's tests run a start, an exit and a
  session end through it, and a lab test runs real panes (#1050). The characterization tests in `foreground.test.ts`
  keep the legacy watch for panes it still owns.
- Evidence reaches the producer from the pump and the input writer as a
  non-blocking per-session signal; neither ever takes the hub's lock or
  waits for the producer, so observation adds nothing measurable to input
  or output latency.
- With the catalog of #1056 in place, `CliId` is built only from it, and
  the desktop view can refuse an id the catalog does not know.

# ADR 0042: Device state lives in a local database; projects and settings sync as documents

- Status: accepted, amended 2026-12-01 (install runs; editor save cleanup
  records), 2026-12-02 (guard helper records) and 2026-12-11 (guard events
  are deferred to #814)
- Date: 2026-12-01

## Context

[Spec 7.5](../spec.md#75-saving-the-layout) saves layout per device and
restores workspaces. [Spec 22.2](../spec.md#222-scope-and-when-a-change-applies)
and 18.2 keep shared settings apart from device-only data. [ADR 0036](0036-agent-workspace.md)
makes Projects part of the product and says they cannot live in webview storage.

[ADR 0013](0013-workspaces-and-status-dots.md) put workspaces in the webview's
local storage, beside the theme and the key bindings, because no other reader
needed them. That no longer holds:

- Restoring a workspace attaches sessions that still exist and shows the Agents
  list, so the backend must read the layout, session records and last known
  status before the webview renders.
- A webview can lose its storage (a cleared profile or a reset of its data), and
  the tabs, panes and notes go with it.
- Projects, shared settings and the phone layout need one writer that sync and
  the phone can trust.

## Decisions

### Four documents, one writer

| File | Holds | Syncs |
|---|---|---|
| `hosts.json` (exists) | Hosts, groups, forwards, host order | yes ([ADR 0030](0030-sync.md)) |
| `projects.json` (new) | Projects and their order | yes, as a new document kind |
| `settings.json` (new) | App values that are shared, and per-host overrides | yes, as a new document kind |
| `state.db` (new) | Everything below | never |

`state.db` holds: named workspaces, tabs and pane trees, the device layout
(sidebar and Inspector width, open tree nodes, pane split ratios), settings
that belong to the device, session records, the last known status of each agent
session, seen marks, confirmed session-to-project mappings, the inventory cache
and recents. The device-only `diff_notes` table stores quoted source lines and
review text by project. Removing a project from the local UI clears its notes
after the project list is saved. A note save holds the project file's writer
lock and checks the saved membership, so another open window cannot recreate
the removed notes. Retrying removal also clears notes left if the database
was unavailable after the list was saved.
A project removed by a cloud merge can leave device-local notes in the database.

The backend is the only writer of all four. The webview never opens a file and,
once the move is done, keeps nothing under `tauminus.*` in its own storage.

### What syncs and what never does

Shared: hosts, groups, projects and their order, and the settings that the
spec marks as shared (App values and Host overrides).

Never shared, whatever the sync target: the device layout, local paths,
forwarding listeners, installed fonts, seen marks (per device, spec 2.2), agent
modes (spec 27), session records, last known status and the inventory cache.
The layout is stored per device and per class, `desktop` or `phone`, so desktop
sizes never reach a phone (spec 7.5). [ADR 0030](0030-sync.md) gets an
amendment when the two new documents join sync.

### Why a database for `state.db`

It is written on every layout, tab and status change. A row update is
O(log n) in the number of rows. Rewriting a JSON file on each change is
O(size of the file), and a drag of a separator would write it again for every
frame. Writes also commit as one transaction, so a crash never leaves half a
layout. A drag writes once, when it ends.

The store adapter owns one connection to an unencrypted SQLite database in WAL
mode. The diff-note fields `quoted` and `body` contain source lines the user
selected and review text the user wrote. Both can contain sensitive material.
These notes stay on the device across application restarts until the user
deletes them, removes the project locally, or successfully sends the matching
note revisions. Cloud sync excludes the table. An explicit Send notes action
delivers the selected project's prepared text to the chosen agent terminal.

Passwords, private keys and access tokens used for authentication belong in the
credential store. Command history uses the encrypted database specified in
[ADR 0008](0008-history.md).

`hosts.json`, `projects.json` and `settings.json` are small, read whole and
written whole, so they keep the pattern of [ADR 0005](0005-saved-hosts.md):
versioned, unknown structural fields rejected, atomic writes, and a check
before each write that the file still holds what was last read. Sync and its
review reuse that pattern for both new documents.

`settings.json` stores values by setting id. A setting id this build does not
know is not a structural error: it is kept as read and written back on every
rewrite, so an older device never erases a value that a newer one saved.

### Versions and files that cannot be read

- `state.db` carries its schema version in `user_version`. A migration runs
  forward only, in one transaction. A migration that fails rolls back and leaves
  the file as it was. The cause decides what happens next:
  - A failure that leaves a healthy file (disk full, a locked file, a permission
    error) is a retryable error. `PRAGMA integrity_check` returns `ok` and the
    data is still readable, so the file stays in place, the UI shows the error
    and the next start retries. Nothing is quarantined.
  - Only a confirmed corruption (the file is not a database, or
    `integrity_check` reports a problem) leads to quarantine.
- A `state.db` with a newer version than the build is refused in place. The
  file is not renamed, not opened for writing and not replaced, and the UI shows
  an error that names the version that wrote it. After a downgrade the
  workspace is therefore still there when the newer build returns. No
  workspace state is read or saved until the user installs a build that reads
  that version or chooses to start empty, which quarantines the file as below.
- A `state.db` that is not a database or fails its integrity check is
  quarantined. The files that exist among `state.db`, `state.db-wal` and
  `state.db-shm` are renamed together to `state.db.broken-<time>` and its
  `-wal` and `-shm` names. SQLite normally removes the WAL and the shm file
  after a clean close, so a corrupt standalone database has one file to move.
  The WAL goes with the database whenever it exists, because it can hold
  committed transactions that are not in the main file. Moving only the main
  file would let a fresh database discard that WAL.
- A quarantine is a sequence of renames followed by a notice, so the store keeps
  a record (a `state.db.quarantine` file) through four phases and removes it
  only at the end:
  1. **Renaming.** The record names the target time and the files to move.
  2. **Creating.** All renames are done. The record now also holds the full
     paths of the preserved files, and the store creates the fresh database.
  3. **Notice pending.** The fresh database is ready and committed. The record
     stays, and the next window shows the notice with the preserved paths.
  4. **Done.** The user dismisses the notice. The store removes the record.
  A restart in any phase resumes from the record. Before phase 1 moves any
  remaining source, it rechecks an existing `state.db`. A healthy database
  may have been restored while a previous launch was blocked: in that case
  normal startup and Start empty both stop with an unavailable error and
  leave the database and record unchanged. The person restoring the files
  can then retire the stale record. If the old WAL does not belong to that
  replacement, its health is checked on a private copy of the database alone;
  the old WAL cannot turn a healthy replacement into a fresh reset offer.
  This check also stops an interrupted
  explicit reset of a healthy file rather than assuming its earlier consent
  still applies. A newly requested reset can still set aside a healthy file
  whose recovery record is malformed, provided that was the refusal shown
  for this choice. The desktop rechecks that refusal under the store lock
  before archiving anything. A changed refusal requires quitting and
  restarting to review the current condition and choose again; an old
  newer-version prompt cannot clear a new malformed record over a restored
  healthy database. A valid in-progress record can still resume the same
  partial reset. A restored source with a newer schema or over a read budget
  is still refused on ordinary startup, even under an existing phase-1
  record. It moves only after a fresh explicit choice for that refusal;
  the pending record and database stay unchanged until then. Otherwise phase 1 finishes the
  remaining renames; phase 2 creates the fresh database if it is not there yet
  (and never reuses a half-written one), and phase 3 shows the notice again.
  The store never creates a fresh `state.db` while the record is in phase 1, and
  a start after phase 2 never opens an empty workspace without the notice
  pending. If a rename fails, the store stays closed and reports the error.
  A transient move or unlink failure is unavailable, including a locked WAL.
  Retrying resumes the same record and timestamp; it never archives that
  record and separates a WAL from the database whose committed pages it holds.
  The record holds the identity and a content digest of every file in each
  archive group, and which of the three names are expected to be absent. A
  file over its read budget is held by identity and size. Each recovery step
  checks these before it moves or lists anything, so a file that replaced a
  member, or appeared beside one, is kept separate or stops the recovery. A
  phase-2 restart also refuses unexplained active sidecars when the fresh
  database has already been installed. It never opens that database with a
  WAL that appeared before the notice could be saved.
  Completed notices check every displayed archive, including files kept by
  an earlier quarantine. An unexpected adjacent file is left untouched; an
  archive that cannot be verified stays in place with a dismissible warning
  and its candidate names, never copied into a new plan. Only an active
  salvage or a missing copied member is rebuilt from verified members under
  an independent basename. Completed historical groups stay in place and
  never enter a new active move or copy plan, including groups over 512 MiB.
  Independently healthy installed state still opens and saves; archive
  ownership does not decide the health of the active workspace. This applies
  to current groups as well as legacy journals, including a byte-identical
  pair restored with new native identities. The active workspace is not part
  of an archive copy. One group verifier makes the membership decision for
  moves, rebuilds, phase handoffs and displayed notices. It resolves every
  member before an attempt creates a copy, then rechecks each source while
  copying it. Later phases carry earlier groups with their identities,
  digests, proofs and expected absences, even when another damaged database
  requires a new quarantine. Startup and a recovery recheck derive the same
  candidates and error from the same observation.
  The committed data is the DB/WAL pair. SHM is a rebuildable index: when the
  pair is verified, moving the index aside cannot prevent opening or saving.
  A missing index can be omitted, and a foreign adjacent index is left alone
  while the proven pair is copied to an independent basename. Retired
  membership also retires its old planned identity; a later sidecar arrival
  cannot override a recorded absence.
  Reading and closing an archive may checkpoint its WAL. A new group records
  a bounded digest of the standalone checkpoint image, computed on a private
  copy of the verified DB/WAL pair before any move. The originals are checked
  again after the copy. Dropping WAL membership requires that image proof;
  changed bytes at the same native identity are insufficient. A saved,
  verified original pair takes priority over a copy missing committed data
  and supplies the complete `(2, dark)` image under an independent basename.
  A new pair that cannot produce a checkpoint proof is marked unprovable,
  rather than mistaken for a legacy group.
  Older groups without checkpoint-image proof are treated separately. If
  the WAL is missing and its committed contents cannot be established, the
  surviving files and the journal stay listed with a dismissible warning
  that names the database and missing WAL. Except for the group being moved
  now (phase 1) or whose fresh database is not installed yet, a finished
  archive yields a group or a saved warning, never an error; strict checks
  apply only to that active group. A change to that active group while its
  fresh database is not installed is refused, and no Start empty choice is
  offered that the same check would refuse, in either phase. An existing
  active database is checked before an unchanged journal is rewritten, so a
  newer-schema refusal and a stale reset after healthy restoration preserve
  the journal. A new missing fresh database still saves verified proofs
  durably before installation. A partial-recovery warning supplements a
  newer-schema or size refusal instead of replacing it, naming both the
  missing or replaced WAL and the newer schema a compatible build may open.
  When a legacy
  phase 2 journal has no archived database or WAL left at its names, nothing
  there needs protection: the fresh database is created with a warning. An
  unreadable or non-file
  finished archive is recorded in the recovery observation as unreadable
  instead of stopping recovery; only the active database files may stop it.
  A changed observation makes an earlier choice stale. An ordinary SQLite
  read and close therefore does not disable saving or recovery. A listed path
  that does not exist is an expected member that is missing for every
  journal format and phase. Expected databases from a frozen group and
  archived recovery journals are tracked the same way with their names and
  proofs; they stay listed with a warning until restored and verified against
  the recorded proof, or the notice is dismissed, and never use an empty
  name. A finished archive that cannot be verified gives a saved warning, and
  only the database/WAL pair decides membership.
  A changed standalone database from a group that never had sidecars remains
  unverified and cannot authorize recovery. Restoring an originally standalone archive
  from a backup may give it a new native identity: an exact bounded digest
  match is accepted only when recorded and actual sidecars are both absent.
  If a recorded copy and its original have both been moved away, a fresh
  Start empty choice can preserve the remaining files separately and restore
  saving. It does not follow or modify either file at its new location.
  A record from an older build has none of this. When it leaves a database and a
  WAL aside and names neither, the store cannot tell whether they belong
  together: it changes nothing and names both files. When a legacy partial
  move can resume, identities, content digests and absences are recorded for
  both the already archived and still active members before another move.
  An old journal with multiple plausible database/WAL pairings cannot select
  one by arrival order. It stops with all candidate names and changes no file
  or journal. Two names for the same regular file are one interrupted Unix
  move and resume; two distinct WAL files, even with equal bytes, remain
  competing. A file whose bytes lack a WAL header is not a competing WAL; it
  stays separate. A journal that names only an archived database cannot
  authorize a later active WAL to join that database. When it names a WAL that
  is still active and not yet archived, its still-active SHM remains with
  that group.
  A fresh, observed Start empty choice retains the earlier salvage behavior
  only when the original WAL is missing or replaced at every recorded
  location: the verified database is preserved independently and any
  replacement gets a separate basename. A warning that committed changes may
  be missing is shown before consent and names the affected database, missing
  original WAL and separately kept unrelated WALs. It stays until its missing
  members verify, dismissal, or the oldest warned entry is evicted at the
  64-entry bound.
  Observation and confirmation cover the
  exact active files, archived candidates and journal; a change requires a
  new informed choice. This does not let ordinary startup present a partial
  database as a complete archive or adopt a replacement beside one. Two
  plausible legacy WALs without ownership evidence still stop even after
  a fresh choice, in either arrival order. Intact active pairs with a foreign
  destination collision and a single unambiguous remaining WAL remain valid.
  Notices retain at most 64 displayed paths. Rotation compares the oldest
  eligible entry across journal-only names and complete groups; it removes
  a group's metadata and paths together and keeps the newest group.
  Saved warnings are kept per archive stamp, are only added to, move with
  their stamp on a rebuild, and protect it from rotation. A warning for a
  frozen group records every member's identity, digest, checkpoint image and
  expected absence, not only the missing member's proof, and a temporarily
  missing member does not discard a surviving proof. The warning leaves only
  after the whole database/WAL pair verifies against the recorded proofs, or
  after the recorded checkpoint image matches the database and the original
  WAL is absent. A rewritten surviving member continues to warn and is named.
  An equal bounded content digest is enough, also for a restored copy; a
  proof that counts only a length also needs the same native identity. A name
  is called missing only while nothing is there. A file that is there again
  without a matching proof is named as not verified as the original. Old
  text-only warnings and journals from an older build have no whole-group
  proofs, so they cannot detect an archive rewritten in place and stay until
  dismissal. The "kept separately" list names only the
  archives it concerns. The 64-entry and 4096-byte bounds are applied when
  writing, before the fresh database is created, so the journal stays
  readable. An unlisted WAL whose copy is over the limit or failed is named
  in a warning and is not copied again on later starts. Partial archive
  warnings and their separately kept WAL evidence remain until dismissal,
  instead of disappearing as ordinary history rotates; when all 64 displayed
  entries have warnings, adding another evicts the oldest warned entry with
  its warning. Rotation never removes archived files from disk. A recovery
  therefore still works after 64 undismissed single-file quarantines.
  An attempt owns each recovery copy until a journal rename publishes it.
  If publication fails, only unchanged copies made by that attempt are
  removed. Originals, foreign members and copies already referenced by the
  published journal are kept, including when a subsequent directory sync
  fails. Repeated failures cannot accumulate unpublished copies.
  A retry that archives the same malformed journal reuses only a regular
  archived name proven to be a hard link to that exact source identity.
  A reused name is not a newly owned copy of the retry.
  Start empty applies only to the files and record that were present when the
  choice was offered, and a dismissal only to the notice that was shown,
  including its visible files and warnings. Writes to the healthy active
  workspace do not expire a recovery-notice dismissal.
  Acceptance includes a restart immediately after the final rename, one after
  the fresh database is created, and one before the notice is dismissed. Nothing
  is deleted.
- The notice says the workspace could not be read, that a fresh one was
  created, and where the preserved files are (the folder and the
  `state.db.broken-<time>` names). Names that are missing at their recorded
  path are marked apart from the files kept in the folder. It is shown at
  each window until the user dismisses it, and not again after. A failed command scrolls its alert into
  the visible dialog body while focus remains inside the dialog. Dismissal
  remains blocked while a command runs. Reading a changed generation resets
  the dialog body to the beginning before further keyboard input, showing
  the folder and the first changed name beside it at both supported narrow
  and wide sizes. Focus moves to the non-action content on every refresh, so
  Enter alone cannot dismiss unseen additions with or without warnings.
- A JSON document that does not parse, or has a newer version, is reported and
  never overwritten ([ADR 0005](0005-saved-hosts.md)).

### Restoring

- A tab whose host or folder is gone stays in place with an error. It does not
  move to the home folder and it does not open a local shell. This replaces the
  rule of ADR 0013 that a deleted host opens a local shell.
- A tab stores the host's id and the project, never an endpoint, a jump host or a
  proxy command. A connection is always read from `hosts.json` when the tab
  opens. A command read back from storage would otherwise run whatever was
  written there.
- Restoring attaches sessions that still exist first and never starts another
  agent (spec 7.5).
- What is read back is checked field by field and bounded: at most 50 named
  workspaces, 2 000 tabs in all (1 936 for named snapshots), 64 KiB per pane tree and
  16 panes in a tab. A pane tree also nests at most 16 splits deep, checked before it
  is normalized, so a long chain of splits cannot cost more than the bytes it
  takes. Projects are bounded too: 2 000 in all, 512 per host and a path up to
  4 KiB. A layout is repaired as it loads so every layout keeps the invariants of
  [ADR 0003](0003-workspace-layout.md): a split of one child becomes the child, a
  child split in its parent's direction is folded in, and sizes that do not fit
  are shared equally.
- The format is unchanged. Older versions can reject an entire workspace with
  more than 64 terminal panes. Reduce the layout and save it before downgrading.

### Tab marks replace status dots

The colour dots of ADR 0013 are replaced. A tab that is off screen shows a mark
with its own shape and name for new output, an error, or a request for input,
so colour is never the only signal (spec 24). Project rows show none. Noting a
mark stays O(1) per output chunk and notifies only when the level rises. Agent
status comes from [ADR 0037](0037-agent-status-from-events.md), not from these
marks.

## Consequences

- The first start of the new build reads the old `tauminus.workspaces` key once
  and imports it into `state.db` in one transaction. The same transaction writes
  an import marker: the id of the import, the time, and a digest of the exact
  payload that was read. The key is deleted only after that transaction commits
  and the rows read back. A workspace that fails
  validation is skipped and reported. If valid legacy data does not fit a bound
  (the old format allows 50 workspaces of 41 one-pane tabs, 2 050 tabs, over the
  cap of 2 000), nothing is imported, the key stays, and the UI reports the
  error and what to remove. Data is never dropped silently.
- The import is safe to repeat. If the app stops after the commit and before the
  key is deleted, the next start finds the marker and compares the key's current
  value with the digest. A value that matches is the payload that was imported,
  so the start deletes the key and adds no rows. A value that differs was written
  later (for example after a downgrade and a save in the old build). It is never
  deleted without being read: the key stays, the start skips the import, and the
  UI reports that the old workspace data changed after the import, with the
  option to import it again as a separate set. Nothing is overwritten. A start
  with the key and no marker imports. A start with the marker and no key does
  nothing.
- The theme, key bindings, sidebar width, update notes and the vault idle
  timeout (`tauminus.vault.idleMinutes`) move the same way, each with its own
  marker, digest and the same rule for a changed value. A user who set the
  idle timeout to one minute keeps one minute, not the default fifteen.
- The webview has nothing to lose: clearing its storage changes nothing.
- A device restores its own layout and nothing else. Two devices of one user can
  never overwrite each other's layout.
- A session record lives as long as a tab or an Agents row refers to it. A lost
  connection or a session that is gone never removes the record by itself (spec
  10). Closing a tab with **Detach** keeps the record while an Agents row still
  refers to it, and the row stays. Closing a tab that no row refers to removes
  its record, and so does deleting the host.
- The backend needs a port for each store in `tauminus-app` and a SQLite adapter
  in `tauminus-store`; the domain gains no SQLite type.

## Amendment: install runs

Amended 2026-12-01 for [ADR 0043](0043-host-installs.md).

`state.db` also holds the table `install_runs`, one row per install or update
the user confirmed on a host: `id`, `host_id`, `runtime`, `account` (the
effective user the commands ran as), `argv` (the ordered list as shown in the
dialog), `argv_digest`, `started_at`, `ended_at` and `outcome` (`succeeded`,
`failed` or `interrupted`). The row is written before the first command. A row
with no `ended_at` at the next start becomes `interrupted`. The table holds no
log text. It never syncs. Deleting the host removes its rows.

## Amendment: editor save cleanup records

2026-12-01, for the M7 editor ([ADR 0041](0041-editor.md), amended in the
same change). The list of what `state.db` holds gains one row type.

- A cleanup record names a staged file that a save may leave on a host:
  host id, target path, staged path and creation time. The editor writes it
  before it creates the staged file (`.<name>.tauminus-save-<random>`) and
  deletes it once the staged file is renamed onto the target or removed.
- The next save of the same target removes the staged paths recorded for it,
  after `lstat` shows a regular file with that name, and never the path of a
  save in flight. The record survives a restart.
- At most 8 records exist per target. Past that no record is written, and the
  Not saved message names the leftover.
- A record holds paths and times and no file contents or secret, so the file
  needs no cipher. It is device state: it never syncs, and deleting a host
  deletes its records without touching the host.

## Amendment: guard helper records

Amended 2026-12-02 for [ADR 0045](0045-guard-helper.md).

- An `install_runs` row of the guard helper has `runtime` `guard-helper`. Its
  run uploads over SFTP and has no shell argv, so `argv` holds the step list
  the dialog shows: `mkdir <folder>`, `put <partial> <size> sha256:<digest>`,
  `rename <partial> <path>` and `<path> version`. `argv_digest` is the
  SHA-256 of that list, as for any other row. The file's digest is in the
  `put` step, so the row names the exact binary.
- A session record of an agent launched on a guarded host holds the agent's
  probe state: `pending` with the launch time, `seen` or `missing`. A restart
  reads it, so a hook seen before the restart is not reported missing. The
  probe is a health signal and never marks an agent guarded.
- The guard event database keeps the highest recorded spool sequence number
  and dropped count for each of the four most recent epochs per host. It
  commits the marks and sealed events in the same SQLite transaction. This
  lets a second broker replay a batch after a lost acknowledgement without
  duplicating or skipping events. Deleting a host removes its marks and
  preserves its recorded history.
- A verified agent registration persists its launch session and project
  sealed to the recordings key. Replay can attach that registration to
  an offline denial while locked, including after a desktop restart.

## Amendment: guard events are deferred to #814

Amended 2026-12-11 for issue #815. The agent probe state, the guard event
database with its spool marks and sealed events, and the registrations it
keeps for replay are deferred to
[#814](https://github.com/KKloudTarus/tauminus/issues/814). The helper's
install records stay.

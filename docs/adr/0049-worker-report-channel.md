# ADR 0049: Worker report channel, separated end states and per-run event log

- Status: Proposed
- Date: 2026-12-18
- Issue: #1008
- Amends: [ADR 0045](0045-guard-helper.md) (adds worker report capability and modes)

## Context

[Spec 26](../spec.md#26-worktrees-and-the-task-loop) lets an orchestrated parent run
start workers and create task worktrees through `tauminus worker` and
`tauminus worktree`. Today that path is one-way and Linux-only:

- `crates/tauminus-domain/src/agent_orchestration/request.rs` parses single-line ASCII
  `RunOperation` packets (`MAX_RUN_REQUEST = 96`) and returns one ASCII byte
  `RunOutcome`.
- `crates/tauminus-guard/src/run_receiver.rs` binds one abstract `SOCK_SEQPACKET` socket
  (`tauminus-run-v2-<euid>-<root_pid>`) to the parent's session (`getsid` +
  `SO_PEERPIDFD`), forwarding requests over a dedicated SSH exec channel
  (`RUN_CHANNEL_HELLO = b"tauminus-run-v2\n"`).
- `crates/tauminus-app/src/agents/run_requests.rs` binds `VerifiedRunCaller` to
  `OrchestrationGrant` (`crates/tauminus-domain/src/agent_orchestration.rs`) and feeds
  `RunReceiver` / `RunDelivery` into `serve_run_requests` and `dispatch_run_request`
  (`apps/desktop/src-tauri/src/agents.rs`).
- Workers inherit no `OrchestrationGrant` and have no authenticated channel back to the
  desktop. A parent learns a worker's outcome or question only by scanning terminal
  output, which is fragile and forgeable by any bytes printed to the pane.
- `AgentState` (`crates/tauminus-domain/src/agent_status.rs`) tracks terminal activity
  (`Activity`) and last-turn evidence (`TurnResult`) for the Agents list, not task
  completion or verifiable stop proofs.
  [Spec 25](../spec.md#25-rules-that-apply-everywhere) rules 1 and 10 keep process, turn
  and task states separate and forbid showing "not known" as stopped or succeeded.
- Retrying an ambiguous `StartWorker` can launch a duplicate worker, and a broken CLI
  flag can loop failed starts without stopping.

## Decision

### 1. Per-turn worker report channel (amends ADR 0045)

This ADR amends [ADR 0045](0045-guard-helper.md#public-command-for-agent-runs) by
granting a worker one narrow right: submitting a report or question for its own active
turn. `tauminus-guard` (`crates/tauminus-guard/src/lib.rs`, `Mode` and `parse`) adds two
worker-facing commands exposed through the installed `tauminus` binary:

- `tauminus report --turn <id> --outcome succeeded|failed --body-file <path>`
- `tauminus ask --turn <id> --body-file <path>`

**Per-turn report token and isolation.** When the desktop starts a worker turn, it mints
a 256-bit CSPRNG token (`ReportToken`, 64 lower-case hex digits, `zeroize::Zeroizing`)
bound to a `WorkerReportGrant { parent_session, worker_session, turn_id }` in
`OrchestrationBook` (`crates/tauminus-app/src/agents.rs`). The token authorizes `report`
and `ask` for that single `(worker_session, turn_id)` and nothing else: it cannot invoke
`worker`, `worktree`, `watch`, `ack`, `stop`, or `delete`, and never reaches
`VerifiedRunCaller` or `OrchestrationGrant`.

- **Storage and delivery:** On the desktop, the token lives only in memory in
  `OrchestrationBook` (never persisted, synced per spec 18.2, or exposed in
  `AgentRowView` / `OrchestrationGrantView`). On the host, the desktop writes it to a
  mode-`0600` regular file `<report-dir>/<turn_id>.token` in a per-worker mode-`0700`
  dir under `$XDG_RUNTIME_DIR/tauminus/report/` (fallback `~/.local/state/tauminus/report/`,
  checked via `lstat` as non-symlink owned by `euid`, per ADR 0045). The worker gets
  only `TAUMINUS_REPORT_DIR` and `TAUMINUS_REPORT_SOCKET`—never the token in argv,
  `TAUMINUS_RUN_EXEC`, or the parent's `run-receiver` socket.
- **Transport:** One `tauminus-guard report-receiver` SSH exec channel runs per
  orchestrated parent run (1 SSH session slot regardless of worker count, respecting
  ADR 0045's OpenSSH `MaxSessions = 10` budget). It binds a separate `0600` Unix socket
  checked with `SO_PEERCRED` / `getpeereid`, accepts only `report` and `ask` frames
  (4-byte big-endian length + UTF-8 JSON, as in ADR 0045), and forwards them to the
  desktop. It holds no `OrchestrationGrant` and cannot emit `RunOperation` frames.
- **Lifetime:** Minted at turn start. `ask` moves the turn to `NeedsAnswer` without
  revoking the token so the worker can finish and call `report`. Settlement revokes and
  zeroizes the token and unlinks the host file immediately: accepted `report`, parent
  `stop`/`delete`, confirmed worker exit, cancellation, `OrchestrationGrant::revoke`,
  or `AgentSessions::end_run`.
- **Body file and limits:** `tauminus-guard` opens `--body-file` with `O_NOFOLLOW`,
  verifies `S_ISREG` (rejecting symlinks, FIFOs, devices), and reads at most `limit + 1`
  bytes of valid UTF-8 with no NULs: **64 KiB** for `report` and **16 KiB** for `ask`
  (new caps chosen here; the parent reads reports into its context, so they stay small). Oversized bodies fail locally with exit
  `2` (`DENY`); the desktop enforces the same cap on receive.
- **Parent delivery and status separation:** The desktop verifies the token in constant
  time against `OrchestrationBook`, confirms `(worker_session, turn_id)` and an active
  `OrchestrationGrant`, and appends a validated `WorkerReport` or `WorkerQuestion` event
  to the parent's run log. The parent receives only validated payloads for the right
  worker and turn. `AgentState` (`crates/tauminus-domain/src/agent_status.rs`) stays
  separate: a worker report updates orchestration `TaskOutcome` and `TurnState` without
  overwriting `AgentState::source` or unlocking `agent_gate` (ADR 0038).
- **Terminal marker fallback:** Terminal marker scanning (`RESULT`/`ASK`/`END`) stays
  only as a fallback for CLIs that cannot execute commands or hosts without a helper
  supporting `report-receiver`. Fallback payloads are explicitly labelled
  `source: "terminal_fallback"` and `verified: false` (versus `source: "command"`,
  `verified: true`). Once a `command` report settles a turn, any terminal fallback for
  that turn is discarded; a fallback never overrides a `command` report.

### 2. Three separate end states and `stop_unknown`

`crates/tauminus-domain/src/agent_orchestration.rs` tracks three orthogonal state enums
per orchestrated worker turn, separate from `AgentState`:

| State | Variants | Rule |
|---|---|---|
| `TaskOutcome` | `Pending`, `Succeeded`, `Failed`, `Unknown` | Set to `Succeeded`/`Failed` only by a validated `report` (or labelled fallback). Exit `0` without a report yields `Unknown`, never `Succeeded`. |
| `TurnState` | `Running`, `NeedsAnswer`, `Settled`, `Cancelled`, `Unconfirmed` | `ask` moves `Running` -> `NeedsAnswer`; accepted `report` moves to `Settled`; exit without settlement moves to `Unconfirmed`. |
| `ProcessLiveness` | `Live`, `Exited(ExitCause)`, `Unverifiable` | Reuses `tauminus_domain::agent_status::ExitCause`. Lost SSH link or failed `ProcessCheck` sets `Unverifiable`, never `Exited`. |

**`stop` and `delete`:** Parent commands `tauminus worker stop <worker>` and
`tauminus worker delete <worker>` request termination through `AgentRuntime` and wait
for confirmed exit. If termination cannot be proven (SSH link lost, timeout, or
`AgentRuntimeError::MayExist`), the desktop sets `ProcessLiveness::Unverifiable`, keeps
the worker record, appends `WorkerStopUnknown` to the run log, and returns
`StopVerdict::StopUnknown` (wire code `stop_unknown`, CLI exit `4` matching
`UNCONFIRMED` in `run_receiver.rs`). `delete` removes the session record only once
`ProcessLiveness::Exited(_)` is confirmed or on an explicit user force-remove.

### 3. Per-run sequenced event log, `watch` and `ack`

Each active parent run in `OrchestrationBook` owns an in-memory `RunEventLog` assigning
a strictly increasing `u64` `seq` starting at `1`. Events cover `WorkerStarted`,
`WorkerStartFailed`, `WorkerReport`, `WorkerQuestion`, `WorkerStateChanged`,
`WorkerStopUnknown`, `CircuitBreakerTripped`, and `RunEnded`.

- **Bounded buffer:** Capped at **1024 events** and **4 MiB** payload bytes per run
  (matching `CHANGES` in `crates/tauminus-app/src/agents.rs` and ADR 0045's outbound
  queue cap). Eviction drops oldest acked events first; if unacked events exceed the
  cap, oldest entries evict and `earliest_available_seq` advances.
- **`tauminus watch --after <seq>`:** Streams every retained event with `seq > after`
  (default `0`), then tails new events. Reading never mutates or deletes entries;
  reconnecting and re-reading with the same `--after` loses nothing.
- **`events_lost`:** If `after + 1 < earliest_available_seq`, `watch` emits a control
  event `events_lost { requested_after, earliest_available_seq, latest_seq }` and closes
  the stream. The client must take a fresh run snapshot (all workers' `TaskOutcome`,
  `TurnState`, `ProcessLiveness`, pending questions, and `snapshot_seq`) and resubscribe
  with `--after <snapshot_seq>`.
- **`tauminus ack <seq>`:** Separate command advancing `acked_seq = max(acked_seq, seq)`
  (refusing `seq > latest_seq`). Delivered once to the parent means
  `event.seq <= acked_seq`—never merely written to a pipe or socket.

### 4. Idempotent run requests and start circuit breaker

**Client-supplied request IDs.** `RunOperation`
(`crates/tauminus-domain/src/agent_orchestration/request.rs`) adds a mandatory
`request_id: RunRequestId` (1–64 ASCII `[A-Za-z0-9_-]`) for mutating operations
(`StartWorker`, `CreateWorktree`, `StopWorker`, `DeleteWorker`). `OrchestrationBook`
stores a bounded per-run receipt table (up to 512 entries) keyed by `RunRequestId`,
consulted before `RunRequest::start_worker` builds `WorkerStartRequest`:

- **In-flight duplicate:** awaits the pending operation and never launches twice.
- **Settled duplicate:** returns the earlier receipt (`worker_key`, `turn_id`, outcome,
  `replayed: true`) with no side effect.
- **Ambiguous (`Unconfirmed` / `MayExist`) receipt:** returns the stored `Unconfirmed`
  receipt on retry so a retry never spawns a silent duplicate; the caller must inspect
  sessions before issuing a new `request_id`.
- **Operation mismatch:** reusing a `request_id` with different arguments returns
  `Refused` (`OrchestrationError::RequestIdConflict`).

**Start circuit breaker.** `StartBreakerState`
(`crates/tauminus-domain/src/agent_orchestration.rs`) tracks `consecutive_failures: u8`
and `open: bool` per parent run:

- Increments on each non-replayed `StartWorker` failure (`AgentError::Runtime(_)` or
  checkout failure in `dispatch_run_request`); resets to `0` on any successful start.
  Replayed `request_id` hits do not increment it.
- On the **3rd consecutive failure**, `open` becomes `true`: new `StartWorker` requests
  fail immediately with `OrchestrationError::StartCircuitOpen` (CLI exit `2`),
  `CircuitBreakerTripped` is appended to `RunEventLog` with the 3 failure reasons, and
  the desktop raises a user-visible attention notice on the parent session. Only an
  explicit user action (or a new parent run) resets an open breaker; the parent cannot.

### Migration from current behaviour

- **Protocol bump:** `RUN_CHANNEL_HELLO` advances from `tauminus-run-v2\n` to
  `tauminus-run-v3\n`, moving from 1-byte `RunOutcome` and 96-byte ASCII packets to
  length-prefixed UTF-8 JSON receipts and operations (`request_id`, `watch`, `ack`,
  `stop`, `delete`) in `run_receiver.rs` and `ConfirmedChannel::serve`
  (`run_requests.rs`).
- **Helper upgrade:** Hosts on helper `0.0.4` (`tauminus-run-v2`) keep serving `worker`
  and `worktree` without `request_id` and use terminal marker scanning labelled
  `source: "terminal_fallback"` until the user updates `tauminus-guard` (ADR 0045:
  helper updates remain user-initiated).
- **UI compatibility:** `AgentRowView` (`apps/desktop/src-tauri/src/agents.rs`) keeps
  `activity`, `result`, and `stale` intact; orchestration views add `taskOutcome`,
  `turnState`, and `processLiveness` separately.

### Threat notes

- **Forging another worker's or turn's report:** Workers run under the same UID as each
  other and as the parent, so `0700`/`0600` modes do **not** stop one worker from reading
  another worker's token file; they only keep other users out. The binding therefore
  rests on two checks together: (1) `report-receiver` identifies the caller's session the
  way `run_receiver.rs` already does (`SO_PEERPIDFD` + `getsid`) and accepts a frame only
  when that session is the `worker_session` of the grant; (2) the 256-bit per-turn token
  bound to `(parent_session, worker_session, turn_id)`, checked in constant time. A
  same-UID process outside the worker's session cannot report even with a stolen token.
  `report-receiver` rejects foreign UIDs and holds no `OrchestrationGrant`.
- **Replay of an old token:** Settlement immediately revokes and zeroizes the token in
  memory and unlinks the host file. Any late `report` or `ask` is refused.
- **Huge body or special-file DoS:** `--body-file` enforces `O_NOFOLLOW`, `S_ISREG`,
  UTF-8, and `64 KiB` / `16 KiB` caps in `tauminus-guard` before send and again on the
  desktop; `RunEventLog` caps at 1024 events / 4 MiB with `events_lost` eviction.
- **Token leakage:** Never in argv (`ps` / `/proc`), logs, webview IPC, or sync.
- **Spoofed terminal markers:** Tagged `terminal_fallback` (`verified: false`), never
  overrides a `command` report, and never unlocks `agent_gate`.
- **Spawn storm:** `request_id` deduplication prevents retry multiplication; the
  3-failure breaker halts broken launch loops and notifies the user.

### Required tests

- **`tauminus-domain`:** `RunOperation` v3 parsing with `request_id` and conflicts;
  `WorkerReportGrant` (wrong worker/turn, settled replay, `ask` keeps token alive);
  independent `TaskOutcome` / `TurnState` / `ProcessLiveness` (`Exited { code: 0 }` ->
  `Unknown`, lost SSH -> `Unverifiable` + `StopUnknown`); `RunEventLog` `seq`,
  `watch --after` replay, `ack`, `events_lost`; `StartBreakerState` trip at 3, reset on
  success, replay non-counting, parent reset refused.
- **`tauminus-guard`:** CLI parse for `report`, `ask`, `watch`, `ack`, `stop`, `delete`;
  `--body-file` rejects symlinks, FIFOs, `> 64 KiB` / `> 16 KiB`, NUL/invalid UTF-8, and
  unsafe token modes; `report-receiver` rejects wrong UID and `RunOperation` frames.
- **`tauminus-app` (`agents/tests`):** `AgentSessions` tests for `report` settlement +
  revocation, `ask`, `terminal_fallback` labelling and non-override; duplicate
  `request_id` (in-flight, settled, unconfirmed, conflicting args); `stop`/`delete` ->
  `stop_unknown` on link loss retaining records; `watch`/`ack`/`events_lost` snapshot
  recovery; 3-failure breaker trip refusing the 4th start.
- **`apps/desktop/src-tauri` (`agents/tests`):** `test_run_operation` composition tests
  for `dispatch_run_request` idempotency, breaker user notice, and zero token leakage in
  `AgentRowView` and `OrchestrationGrantView`.

### Scope and open questions

- **Linux SSH hosts only**, like today's run grant (`SOCK_SEQPACKET`, `SO_PEERPIDFD`,
  `getsid`). Local Windows and macOS workers, which is where Studio users run most
  delegation today, need their own caller identification (for example a named pipe with
  the client process ID checked against the worker's job object on Windows). That is a
  follow-up ADR, not part of this one.
- **Parent answering a question** (`answer` for a `WorkerQuestion`) is not decided here.
  Answering a permission prompt grants the worker a new right, so it must stay with the
  user unless Studio shows its own confirmation; free-text and choice questions may be
  answered by the parent. Tracked as FEAT-034.
- **Persistence:** the event log and receipts live in desktop memory. Surviving a desktop
  restart belongs to the session-restore work (FEAT-023, BUG-024).
- **Sunset of `tauminus-run-v2`:** when the fallback path for old helpers is removed.

## Consequences

- Workers report structured outcomes and questions without screen-scraping, while legacy
  CLIs retain an explicitly labelled `terminal_fallback` path.
- Parents lose no events across reconnects (`watch --after` + `ack`) and recover via
  snapshot on `events_lost`.
- Each orchestrated parent run uses one extra SSH exec channel (`report-receiver`)
  beside `run-receiver`, leaving ~3–4 OpenSSH `MaxSessions` slots for panes and
  transfers on default-configured servers (ADR 0045).
- `RunEventLog`, `receipts`, and `WorkerReportGrant` stay in desktop memory per run and
  end with the desktop or parent run, matching `RunReceiver` (`run_requests.rs`).

## Alternatives

- **Reuse the hook journal (`tauminus-guard status` / `journal`):** Rejected. The
  journal is append-only, authenticated only by `TAUMINUS_AGENT` in the environment,
  line-bounded for status events, and offers no synchronous acceptance/refusal receipt.
- **One `report-receiver` SSH exec channel per worker:** Rejected for this slice. It
  isolates workers by Linux `getsid`, but spends one OpenSSH `MaxSessions` slot per
  active worker and exhausts the default 10-slot limit at 4–5 workers. Revisit when a
  host daemon exists (ADR 0045 D45).
- **Pass report tokens in `TAUMINUS_REPORT_TOKEN` env var or CLI flags:** Rejected.
  Environment variables cannot rotate per turn for a multi-turn worker, and CLI flags
  leak tokens via `/proc/<pid>/cmdline` and `ps`.
- **Infer `TaskOutcome::Succeeded` from exit code `0` or `AgentState::Idle`:** Rejected.
  Violates spec 25 rules 1 and 10; an agent exiting cleanly without completing its task
  must report `Unknown`, never `Succeeded`.

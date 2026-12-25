This file defines the agent call data model, state transitions and delivery rules, and line numbers refer to commit c0054f7f.

## Data types

These types are new. A `SessionId` identifies a terminal. A `LaunchToken` identifies one agent launch. Shorten the token only for display as specified in [protocol.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/protocol.md).

```
pub enum CallState { Opening, Working, Asking, Idle, Ended }

pub enum Reason {
    Finished, Error(String), Esc, ClosedByUser, Stopped, Exited(Option<u32>),
}

pub enum AgentEvent {
    Started(String),
    Working,
    Asking,
    Stopped(Reason, Option<String>),
    Ended(Reason),
}

pub struct Limits {
    pub max_depth: u32,
    pub max_children: Option<u32>,
}

pub struct AgentNode {
    pub session: SessionId,
    pub parent: Option<SessionId>,
    pub token: LaunchToken,
    pub cli: AgentCli,
    pub host: HostRef,
    pub folder: Option<String>,
    pub conversation: Option<String>,
    pub headless: bool,
    pub first_line: Option<String>,
    pub started_ms: Option<u64>,
    pub stopped_ms: Option<u64>,
    pub state: CallState,
    pub last_stop: Option<StopReport>,
    pub answer: Option<String>,
    pub held: Vec<String>,
    pub worktree: Option<TaskTree>,
}

pub struct StopReport {
    pub reason: Reason,
    pub excerpt: Option<String>,
    pub detail: Option<String>,
    pub path: Option<String>,
    pub branch: Option<String>,
}

pub struct TaskTree {
    pub path: String,
    pub branch: String,
    pub base: String,
}
```

`AgentCalls` keeps a `HashMap<SessionId, AgentNode>` in memory for launches with the feature enabled. `Started` carries the CLI's reference. If the conversation changes within a session, discard the previous conversation's `last_stop`. Temporary addresses and credentials for delivery belong to the adapter connection and live only in memory. The `folder` is the actual launch directory, including when New agent uses the default home. The `held` field holds messages for TUIs that receive only at turn end and for running headless workers. A `TaskTree` exists only after Git creates the worktree successfully.

A plain shell already has a `SessionId`. When a CLI typed by hand calls `start`, put that ID in the worker's `parent`. Use this session as the root at depth 0 and read limits from the terminal's launch directory. A `wait` without an ID finds workers by this same `parent`. Create no `AgentNode`, adapter or launch token for the shell. The sender line uses the short terminal ID as in [protocol.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/protocol.md). A CLI typed by hand gets its status from the app's existing observation mechanism, as described under [State](#state). Workers keep running when the terminal closes.

## State

Two places hold state. Each answers a different question. `AgentState` in `domain/agent_status.rs` is the sole source for everything the user sees in the Agents list, tabs, the `need attention` count and notifications. `CallState` serves only `ls`, `wait`, `read` and `send`. The UI reads it only to add the `Starting` tooltip while a worker is `opening`. Status, colour and counts never come from it.

- Each adapter `AgentEvent` enters `AgentState` once as `Evidence::Hook` for every CLI, including headless workers. `Working` becomes `Working`, `Asking` becomes `NeedsInput`, `Stopped(Finished)` becomes `Completed`, `Stopped(Error)` becomes `Failed` and `Stopped(Esc)` becomes `Cancelled`.
- While the CLI reports OSC 7501 itself, the rule in `AgentState` lets that report decide when the CLI is working, asking or idle. Hooks still decide how the turn ended. The PR that answers OSC 7501 in the agent status EPIC owns this rule. In one recorded Claude Code run, the user approved a command at 35.7 s. OSC 7501 reported `working` at 36.3 s. The next hook arrived only at 54.8 s when the command finished (measured).
- `CallState` takes the change to `working` or `asking` that a hook or OSC 7501 reported. It does not take the final activity in `AgentState`, because a prompt seen on the screen can override that one. State inferred from screen rules is for display only. It never makes `wait` return or decides delivery.
- Claude Code, Codex and OpenCode all report `blocked` when asking for permission and `working` when answered (measured on recordings of all three). Their adapters need no extra hooks for these two events. If an older CLI lacks OSC 7501 reports, the UI still has screen rules, but `wait` cannot tell that the worker is asking and prints only `still running` (not checked).
- After the trust dialog closes, the CLI goes back to waiting without having run a turn. Then `CallState` returns to the state before the question. An `Interrupt` while idle creates no additional stop.

| Input | Next state | What the app does |
|---|---|---|
| Receive `start` or open New agent | `opening` | Record the node before spawning. For the first task, record the start time as soon as the task arrives. |
| `Started` | `idle` for an empty launch, `opening` while delivering the first task | Update the reference. For a worker, wait for a working or stop signal. If hooks begin only with the first prompt, an empty New agent may still show `opening`. |
| The CLI reports work, a headless process starts or the app delivers successfully to an `idle` agent | `working` | At the start of a new turn, clear `last_stop` and restart timing. The `read` command takes the current screen. |
| The CLI reports a question | `asking` | Wake waiting commands. The UI shows Needs input from `AgentState`. The user answers in the worker's terminal. |
| `Stopped(reason, answer)` | `idle` | Record the stop time and update `last_stop`. Replace `answer` if there is a new answer. The notice includes only this turn's answer. |
| `Ended(reason)` | `ended` | Discard held messages, handle the worktree, then publish `ended` with `last_stop` and tell the opener exactly once. Include the latest available answer on close. |

- `started_ms` and `stopped_ms` hold the turn start and end times in memory for `read`, `ls`, `wait` and the card in [ui.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/ui.md). A new turn clears the end time. Repeated `Working` or resuming after `asking` keeps the start time. Omit elapsed time if the timestamps are unknown after reopening the app.
- When `send` returns `delivered` for an `idle` target, the app updates state before replying to the helper. This keeps `wait` from returning the previous result. Only `CallState` changes immediately. The UI waits for the CLI's first report. For a prompt typed by hand in Claude Code, that report arrives after about 0.1 s (measured). Timing for a message delivered through a dedicated channel has yet to be measured. If the CLI receives a message without running a turn, the UI still correctly shows idle, `wait` prints `still running` and `read` shows the screen. Held messages and delivery errors leave state unchanged.
- `send` delivers through the adapter's own channel without typing into the terminal, so it does not go through `agent_gate::check` (`domain/agent_gate.rs`, from code). That gate still blocks all automatic typing by the app. When a message arrives while Claude Code has a permission dialog open, it waits and enters the conversation only after the user answers (measured three times, including approval and refusal). Test this case on Codex, OpenCode and other CLIs before enabling them.
- In `AgentEvent`, `Stopped` takes `Finished`, `Esc` or `Error`. `Ended` takes `ClosedByUser`, `Stopped` from the `stop` command, `Exited` or `Error` on launch failure. Use the source of the close request to distinguish a user closing the worker from `stop`. When a TUI exits on its own, the app uses `Exited` with the `Option<u32>` code from `SessionEnd.code` at `app/session/view.rs:39` (from code). If the link drops before exit is confirmed, keep the last state and report a connection error when host access is needed.
- For `idle` or `ended`, `read` takes `answer` even after the tab closes. Discard the result when both worker and opener have ended. Discard a root agent's result when it ends. If workers remain in the group, keep the links and root directory to calculate limits. Workers keep running if their opener ends first.
- Use the node's `last_stop` so a `wait` with an ID prints the correct latest result. The `excerpt` field becomes `answer` in the `wait` reply. Leave `excerpt` empty for a `Stopped` without an answer. For `Ended`, take the beginning of the latest answer if available.

## Reading the screen during a turn

`AgentCalls` gets text only on a `read` in `opening`, `working` or `asking`. The app uses the session's existing model without reading the PTY byte tail. In `app/session.rs`, `SessionManager` uses `self.control(id)?` and locks `control.screen` as at `app/session.rs:2159` (from code). Call a new function in `impl ScreenHistory` in `app/session/screen.rs`.

```
pub(super) fn screen_text(&mut self, asking: bool) -> Result<String, SessionError>
```

- Call `materialize()` to bring frames still in the journal into `avt::Terminal` (`app/session/screen.rs:178`, from code). Check `checkpoint_available()` as in `snapshot()` and return `SessionError::ScreenCheckpointUnavailable` if the model cannot be read. Use the current screen even without a pane or holder. When the app reconnects, the holder redraws the screen through `end_repaint` (from code).
- Take `terminal.cursor().row` even with a hidden cursor. Iterate over `terminal.screen().visible_lines()` and call `line.text()` on each row. These rows match cursor positions, exclude scrollback and keep wrapped rows separate (`vendor/avt/src/engine.rs:87`, `vendor/avt/src/engine.rs:157`, `vendor/avt/src/line.rs:662`, from code).
- When `state == CallState::Asking`, pass `true` to take every row, including the question and choices. For `opening` or `working`, take only rows above the cursor row to exclude the input box and draft. If the cursor is on row 0, take every row. Select rows before filtering text.
- Replace each run of characters in the ranges `U+2500–U+259F` and `U+2800–U+28FF` with one space. Reduce consecutive whitespace to at most two spaces and trim both ends. Drop rows without a Unicode letter or digit.
- Take whole rows from the bottom until another row would exceed 2,000 Unicode characters, counting LF between rows. Return the rows in display order. Return an empty string if none remain. The helper adds the status line as in [protocol.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/protocol.md).

## Headless turns

- Every run is a new terminal session with a new `SessionId`, because `SessionManager::reserve_as` in `app/session.rs` refuses an ID that this run of the app has already used (from code). The launch token stays the same, so the short ID and the card stay the same. Before the process starts, the app moves the node to the new `SessionId` under the `AgentCalls` lock: the map key, `session`, the `parent` of the worker's own workers and the rows in `agent_links`. Not tried in the real app.
- The worker keeps its ID, conversation and worktree across turns. Each run uses the same terminal and holder launch path as a TUI. The `first_line` field keeps the first task line in memory for the card. Clicking the card after exit reuses the output in the session. Closing the output tab or window only detaches the view. A hook can provide the answer. Otherwise take it from that run's output. The app emits a single stop when the process exits. Recording `ProcessReport::Exited` for each turn in `AgentState` would end the entire row. Record it only when the worker closes.
- For exit code 0, the app emits `Stopped(Finished, answer)`. For any other code it emits `Stopped(Error(detail), None)`. Both return the worker to `idle` and tell the opener. The app completes waiting commands before delivering held messages.
- When the worker is `idle`, `send` starts a new turn with `resume` set to the same conversation reference. During a run, the app holds messages in order for the next turn. Report an error if the CLI cannot resume or the reference is missing when a follow-up needs it.
- Both `stop` and closing the card take the worker to `Ended`, even when idle. If the app is closing the process for this request, it reports only the end corresponding to the source of the close request. Only then does it handle the worktree.

## Waiting and telling the opener

`wait` checks state and registers the wait under the same lock. A command with an ID tracks that agent alone. A command without an ID tracks direct workers that are `opening` or `working` at call time. If there are none, return `none running`. The first transition outside these two states completes the command. After 50 seconds, unregister the wait and return `still running`. Also unregister it when the client disconnects. Never hold the lock during I/O.

When a worker stops or ends, the app completes the `wait` calls tracking that worker. If the opener is still running, has a receiving channel and has yet to receive the result through one of these calls, the app sends the same content through `send`. For a plain shell, return it only through `wait`. The opener can also call `read`. A command from another agent does not count as the opener's command. The `asking` state only makes `wait` return. A `wait` started after the event still reads the current state.

Ordinary messages and the first task have exactly one header line as below. The rest is verbatim.

```
[tauminus from 19a627af]
Also check the tests.
```

A stop message uses the worker's ID. Use the same spelling for the wire `reason` field and the second line of the message. Line two reads `finished`, `error`, `Esc`, `closed by the user`, `stopped` or `exited`. For `Error` with details or `Exited` with a code, append a colon, one space and `detail` on the same line. These examples show a remaining checkout and a long answer cut short.

```
[tauminus from 78ef105c]
exited: 0
worktree: /src/shop-task-cart
branch: task/cart
Tests pass.
```

```
[tauminus from 78ef105c]
finished
The first finding is ...
tauminus read 78ef105c
```

Print the `worktree:` and `branch:` lines only when the corresponding `path` and `branch` are present. On a Git error, add the cause to `detail`. Join multiple details with `, `. To keep the message short, take at most the first 2,000 Unicode characters of the answer (not checked). If cut, add a newline and exactly `tauminus read <id>`. Keep the full answer in memory. The opener can read it while the worker remains `idle` or `ended`. During a new turn, `read` switches to the screen.

## Link table

Add migration V16 after V15 in `store/state/schema.rs` (from code). Use the existing `StateStore` for SQLite and memory. Store sessions in full hex. The root agent also gets a row to reconnect its conversation.

```
CREATE TABLE agent_links (
    session TEXT PRIMARY KEY NOT NULL,
    parent TEXT,
    conversation TEXT
);
```

- Write on receipt of a launch and update `conversation` when the adapter reports a new reference. A reference is an ID or locator string without credentials or content. The first task line and timestamps live only in memory. The app never saves tasks, answers, screens, messages or turn state in the table, temporary files or logs. The Qwen inbox file follows [adapters.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/adapters.md).
- When an agent becomes `ended`, delete its row if no worker still needs the link. Walk up the chain to remove ended ancestors with no remaining workers. Failure to list a holder alone does not prove a session has ended.
- When the app reopens, get the token and CLI from `HeldAgent` at `app/ports.rs:1164` (from code), match by session and load the links. To recover the root folder while the holder lives, add `folder: Option<String>` to `HeldAgent` in `HeldNote`. The holder keeps the note in memory (`domain/hold/launch.rs`). If the root directory is no longer known, including for a plain shell, return `config` on a further launch. Use the state the adapter can read, or `opening` until the first signal. If the inbox address or token is missing, return `cannot_receive` until the CLI supplies it again. Never reread old transcript content to populate `read`.

## Launch limits

```
max_depth: 2
max_children: 4
```

Each `start` follows `parent` to the root and rereads `.tauminus/agents.yaml` in the root's launch directory through `HostFs`. Neither `cd` nor a worker's worktree changes that location. The root agent is at depth 0. For a missing file or key, `max_depth` defaults to 2 and `max_children` to `None`. The example above allows each opener four direct workers at once.

Read a YAML mapping with two optional keys whose values are nonnegative integers that fit in `u32`. An empty file uses defaults. Report `config` for an unknown root folder, a read failure, an invalid type, a duplicate key or an unknown key. Give the path and line if the parser provides a position. The next `start` rereads the corrected file.

Under the same lock used to add the node, check that the opener's depth is below `max_depth` and the number of direct workers yet to reach `ended` is below `max_children` if set. Count both `opening` and `idle`. A value of 0 prevents launches at the corresponding level. Editing the file leaves running agents open.

## Check from Settings

Use the device state key `agents.calls.<host>.<cli>`, where `host` is `local` or the saved host ID and `cli` is `AgentCli::id()`. For example, after a successful check, `agents.calls.local.opencode` holds `{"enabled":true,"checked_version":"2.6.3"}`. Before any success, `checked_version` is `null`. The switch defaults to off. Changes apply to new launches. Turning it on opens a real terminal window through New agent with the same Settings and adapter. Use the following first task with `[tauminus from Settings]` as the first line. If the CLI has no delivery method, open an empty terminal to observe hooks and show what could not be checked.

```
Reply with the word OK. Do not use any tools.
```

| Mark | Evidence |
|---|---|
| `Hooks report` | The CLI in this check reports a hook or equivalent event. |
| `Message received` | The CLI reports receiving the test prompt, for example through `UserPromptSubmit` containing the test text or a receipt event from that session's own inbox. A successful socket write alone is insufficient. |
| `Answer readable` | When the exact turn that received the test prompt stops, `read` returns `kind: "answer"` with that turn's answer. A result of `kind: "screen"` never counts, even if it contains `OK`. The answer may differ from `OK`. |

The user handles login, trust and permission in the window. Replace the saved version only with all three marks. Leave a mark blank if evidence is missing. Errors, early closure or a missing version preserve the last successful value and leave the switch unchanged. The `Check` button repeats the same check. The version identifies only the latest successful check. The app never uses it to refuse a CLI launch.

This file defines the agent call settings, worker UI and IPC, and line numbers refer to commit c0054f7f.

The [mock](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/mock/index.html) shows each screen. This file gives the wording and behaviour.

## Command line

In `Agents & sessions`, the `Command line · This computer` section has one row, `tauminus command`. Before installation it shows `Not installed` and an `Install` button. After installation it shows `Installed` and a `Remove` button. On installation failure, show `Could not install: {reason}`. SSH hosts have no such row because the app provides the helper for agents running on the host.

## Worker tabs

Add a Switch to `Session behavior` with ID `agents.workerTabs`. It defaults to off, takes effect immediately and syncs like `workspace.agentsRegion`.

```
Show worker tabs
Give each worker a tab in the workspace. When off, workers stay in the Agents list and open in a window.
```

The setting changes only where the session appears. Turning it on gives running workers tabs immediately. Turning it off removes worker tabs from the tab bar and leaves the workers running. Headless workers never open a tab automatically in either mode.

## Settings per host

Put `Agent calls · {host}` directly below `Command line`. Use `This computer` locally and the host name for SSH. Each CLI has one Switch, off by default, with the accessible name `Agent calls for {cli} on {host}`. List only CLIs found on that host. Start the section with one line of description. Until the command is installed, disable the switches and replace the description with the second line.

```
Agents you turn on can open, read, message and stop each other. Applies to new sessions.
Install the tauminus command first.
```

If the adapter needs to install a file, also show `Installs {path}.` Show the current version and `Last successful check: {version}` or `No successful check yet.` The version is for information only. Turning off the switch preserves open sessions and the last successful check version.

## Check in a terminal

Successfully turning on the switch opens a `Check {cli}` window like the worker window. The header shows the host and three marks. Each mark has its own icon without text. Grey means waiting. Green with a tick means passed. Hover or focus shows an explanatory tooltip. While the switch is on, `Check` reopens the same window. Use a real terminal as for New agent on the selected host. The user signs in, confirms trust and answers permission prompts. The app delivers exactly these two lines through the adapter without typing in the input box.

```
[tauminus from Settings]
Reply with the word OK. Do not use any tools.
```

| Mark | When it passes |
|---|---|
| `Hooks report` | The CLI in this check reports a hook or equivalent event. |
| `Message received` | The CLI confirms receipt of the test prompt. A successful write to the delivery channel alone is insufficient. |
| `Answer readable` | When the exact turn that received the test prompt stops, `read` returns `kind: "answer"` with that turn's answer. The answer may differ from `OK`. Even if it contains `OK`, `kind: "screen"` never counts. |

| Mark | Tooltip while waiting | Tooltip after passing |
|---|---|---|
| `Hooks report` | `Waiting for the CLI to report its state.` | `The CLI reports its state to Tauminus.` |
| `Message received` | `Waiting for the CLI to receive the test message.` | `The CLI received the test message.` |
| `Answer readable` | `Waiting for an answer Tauminus can read.` | `Tauminus can read the CLI's answer.` |

Save the version only when known and all three marks pass as in [model.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/model.md). If there is no delivery channel, open an empty terminal and show `This CLI cannot receive the test message.` Leave marks blank where evidence is missing. Closing the window ends the check session. Closing early or encountering an error leaves the switch and saved version unchanged.

## Agents

Workers appear directly under their opener in launch order. For a CLI typed by hand in a plain shell, group workers under that terminal by session. The CLI's status comes from the existing observation mechanism. Indent one step per level. When grouping by status, only the top-level agent's own status determines the group. Workers follow it with their own status and unread marks. The heading count includes only top-level agents, while `need attention` still counts workers. Worker rows are shorter with smaller text. One unbroken line joins the opener to its last worker. When grouping by host, keep this order within each host. If the opener is missing, move the worker to the top level.

- A row with a tab uses the tab name, falling back to the CLI name. A `headless` card shows the CLI, the first line of the task as its name, `Headless` on the line below, the status and the duration of the current or most recently completed turn. Restart timing on a follow-up. After reopening the app, omit anything no longer in memory.
- Status, colours, icons and wording come from the agent status EPIC's `displayStatus(row)` for workers and regular agents alike. `Needs input` and `Failed` are red. `Done` is teal for a newly finished turn the user has yet to see. `Working` is yellow, `Idle` green and `Unknown` grey. The UI has no separate word for `opening`. The row shows `Working` with the tooltip `Starting`. Held messages leave status unchanged.
- Opening a worker window or its output counts as viewing it, so `Done` becomes `Idle` just as when opening a tab.
- The status bar, rail and popover use `attentionCount` and say `{n} need attention`. The count includes agents asking for input and unseen `Failed` agents. Each worker counts like any other row. Notify the user when a worker asks or fails as for any agent. A finished worker sends no system notification because the opener already receives the result. Click a row asking for input to answer directly in the worker's terminal. Tauminus never answers for the user. Headless runs never ask the user.
- The shared `Actions for {name}` menu offers `Open`, `Mute session notifications` or `Unmute session notifications`, `Mark as read` or `Mark as unread`, `Session info` and `Cancel task` under the existing conditions. Workers also have `Close` to end them even when idle. Headless cards replace `Open` with `Open output` and omit `Session info` and `Cancel task`.
- On `ended`, remove the row or card from Agents. Any open tab keeps the last screen. Until the opener ends or the app exits, `ls` still shows `ended`, `wait` returns the reason and `read` returns the latest answer if available as in [protocol.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/protocol.md). A remaining worktree appears in the project tree.

## Viewing workers and output

- A regular worker runs as soon as the core opens the session. Keep the selected tab, focus and draft intact.
- With `Show worker tabs` off, clicking the row, `Open` or a Needs input notification opens the worker window. It has one header, an edge-to-edge terminal and no footer. The 40 px header shows the CLI icon, worker name, then CLI, project and worktree on the left. On the right are the status, `Open in tab` and a close button. The user types and answers directly in the terminal. Esc goes to the CLI. The close button, close-tab shortcut or a click outside only dismisses the window. The worker keeps running. `Open in tab` moves just this worker into a tab. Only one worker window can be open at a time.
- With `Show worker tabs` on, the worker has a background tab. Clicking the row or `Open` focuses the existing pane. If the pane is missing, find the live session by key and reattach, even after a workspace change. Never run the CLI again for this.
- With `--headless`, create only a card. Clicking the card or `Open output` opens that turn's read-only terminal in a window with the setting off and in a tab with it on. The window header says `Read-only output`. Use the output still in the session. Allow scrolling and copying. Send no keystrokes or paste. Both zero and nonzero exits return the worker to `idle`. When `send` resumes the same conversation, the card keeps its ID and opens the new turn's output. If resume is impossible, return an error to the caller.

## Closing and quitting

Use the existing close-tab dialog. Worker windows and read-only output tabs close immediately and detach only the view. Closing an interactive tab or choosing `Close` on a card affects only that worker. Report `closed by the user` only after the end is confirmed. The opener receives the result through `wait` or one message if it has a receiving channel, as in [model.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/model.md).

| Case | Close dialog text |
|---|---|
| Running local tab | `Close {name}?` · `This is an agent in a local terminal. Closing the tab ends its process.` · `Cancel` · `End process` |
| Worker without a tab | `Close {name}?` · `This is an agent in a local terminal. Closing it ends its process.` · `Cancel` · `End worker` |
| Tab with a holder on the host | `This is an agent kept on its host. Closing the tab ends its process.` When disconnected, the second sentence reads `Closing the tab ends its process once the host can be reached.` |
| Headless card | `Close {name}?` · `This is a headless worker. Closing it ends the worker.` · `Cancel` · `End worker` |
| Worker whose opener is still running and can receive messages | `{name} opened this worker and will be told when it ends.` |
| Agent being closed has workers | `1 worker it opened keeps running.` or `{n} workers it opened keep running.` |
| This launch created a worktree | `Tauminus removes the worktree and branch {branch} only if nothing changed.` |

On quit, use `Quit tauminus?` and `Quit tauminus`. Count each running session once, including headless workers whose output has never been opened. Only terminals with holders can keep running. If there are any, keep `Quit and end terminals` and `Cancel`. Otherwise use `Keep running`. If agents keep running, add `Agents cannot message each other until you open tauminus again.` For headless workers or undelivered messages, add `1 headless worker` and `1 message not delivered yet` to the list of what will stop, as applicable. Reopening the app never sends missed messages.

## Missing data and errors

| Place | Empty or loading | Error |
|---|---|---|
| Settings | Show `No agent CLIs found.` or `Checking installed agents…`. Disable the switch being saved with `Saving changes…`. | Show `Could not read agent call settings. Rescan to retry.` On write failure, keep the old value and show `Could not save changes: {reason}`. |
| Check window | Show `Opening terminal…` and three blank marks. | Show `Could not check {cli}: {reason}`. |
| Agents | Show no empty row before the first snapshot. For an empty list, show `No agent sessions`. | Show `Could not load agent sessions: {reason}` and `Retry`. If opening a worker fails, show `Could not open {cli}: {reason}`. |
| Tab | Show `Opening…` while attaching the session. For empty output, show `No output yet.` | If the interactive terminal has ended, show `This agent's terminal is closed.` If the output is lost, show `Output is no longer available.` |

For other errors, show the cause at the point of action. Never save tasks, output or messages in the layout, logs or Settings.

## Keyboard and narrow windows

- The worker window focuses the terminal and uses F6 like the check window. On close, restore focus to the row clicked. At narrow widths the window fills the screen.
- Use Tab to reach the row and menu button, then Enter or Space to open. Add `Opened by {name}` to the accessible name alongside the CLI, status and card task. Keep the list flat. Never rely on colour alone for status.
- The check window focuses the terminal. F6 moves between terminal and header. Esc in the terminal goes to the CLI. Esc in the header closes the window. Restore focus to the opening control. Use `role="status"` to announce the mark name and tooltip sentence when a mark changes and `role="alert"` for errors.
- At narrow widths, stack Settings rows vertically and let Dialog take the full width. Reduce indentation, keep worker rows at least 44 px high, shorten names and tasks with `truncate` and keep the status and menu visible. Use the Agents tokens `--tm-row-radius`, `bg-hover`, `text-muted` and `--tm-status-*`.

## IPC and files to change

The prefixes `domain/`, `app/`, `agents/`, `guard/`, `pty/`, `ssh/` and `store/` stand for `crates/tauminus-<name>/src/`. The prefix `tauri/` stands for `apps/desktop/src-tauri/src/` and `web/` for `apps/desktop/src/`. Locations with line numbers are from code. These are the web types after the client handles errors. The three Settings commands, tab opening event and `call` field are new.

```
type Host = string | null
type Setting = { enabled: boolean, checkedVersion: string | null }
type Check = { hooks: boolean, received: boolean, readable: boolean,
               checkedVersion: string | null, error: string | null }
agent_calls_settings(host: Host, cli: string) -> Setting
agent_calls_set(host: Host, cli: string, enabled: boolean) -> Setting
agent_calls_check(host: Host, cli: string, onEvent: Channel<Check>) -> SessionHandle
agent-child-opened: { session: SessionHandle, key: AgentKeyView }
agent_list(onEvent: Channel<AgentListEventView>) -> void
AgentRowView.call?: {
  session: SessionHandle, openedBy: AgentKeyView | SessionHandle | null, headless: boolean,
  state: "opening" | "working" | "asking" | "idle" | "ended",
  firstLine: string | null, startedMs: number | null, stoppedMs: number | null,
  branch: string | null, hasHeld: boolean, error: string | null
}
session_list() -> LiveSessionView[]
session_close(id: SessionHandle) -> void
```

In `Host`, `null` means this computer. The `openedBy` field is the opener's key, a plain shell's `SessionHandle` or `null` when there is no opener. The check window receives the latest marks through the channel for that call. Only interactive workers emit `agent-child-opened`. The web client opens a background tab when `agents.workerTabs` is on. Both kinds use the Agents stream of `rows`, `row` and `removed`. Closing a card calls `session_close` with the worker session even after the process exits.

| File | Change |
|---|---|
| New `tauri/agents/calls.rs`, `tauri/command_names.rs:94`, `tauri/lib.rs:187` | Implement the three commands, register permissions and generate bindings with `cargo xtask bindings` following repository conventions. |
| New `tauri/command_line.rs`, new `web/features/settings-dialog/CommandLine.tsx` | Install and remove the `tauminus` command. |
| `web/ipc/fake-agents.ts`, `web/ipc/fake-seed.ts`, `web/ipc/fake-preflight.ts`, `e2e/fixtures`, `e2e/screens.spec.ts` | Use the [sample data](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/mock/data.mjs) and capture the new screens. |
| `web/ipc/agents.ts`, `web/features/settings-dialog/AgentInventory.tsx:296` | Connect the client and fake. Use Switch as in `LocalAgentDefault.tsx:234`. The new `AgentCheckDialog.tsx` uses `web/features/terminal/TerminalDialog.tsx`, `TerminalView.tsx:47` and the terminal's `controller.ts:505`. |
| `tauri/agents.rs:586`, `tauri/agents.rs:722`, `web/features/agents/agents-list.ts:209`, `agents-store.ts:76`, `AgentsRegion.tsx:193` | Extend row data, regroup when the opener changes, use AgentRow for cards too and connect Needs input. |
| `web/features/agents/AgentsRegion.tsx:162`, `web/features/workspace/saved-workspaces.ts:842`, `workspace.ts:469`, `workspace.ts:1021`, `web/features/terminal/controller.ts` | Use `web/ipc/sessions.ts:688` and the session spec in `useOpenRow`. Add background opening to `openTemplate` and `#add`. Attach read-only output through the existing terminal. |
| New `web/features/agents/WorkerDialog.tsx`, `domain/settings.rs`, `web/features/settings-dialog/catalog.ts`, `hub.ts` | The new `web/features/terminal/TerminalDialog.tsx` provides the shared frame for worker and check windows, built on Dialog in `bare` mode. Add the `agents.workerTabs` setting. |
| `web/features/workspace/tab-controller.ts:320`, `close-tab.ts:67`, `TabDialogs.tsx:35`, `tauri/commands.rs:415` | Calculate close impact, distinguish output tabs from cards and pass the source of the close request to the core. |
| `web/features/lifecycle/quit-impact.ts:119`, `QuitDialog.tsx` | Include workers without panes, deduplicate by session and show the actual consequences of quitting. |

## Tests and manual checks

- Use a fake to check two independent hosts, the off default, write failure, an early hook, each missing mark, `OK` only on screen, an answer from another turn, early closure and a version change. Only a fully successful check replaces the version.
- In `agents-list.test.ts`, `AgentsRegion.open.test.tsx`, `close-tab.test.ts` and `quit-impact.test.ts`, check ordering, workers under a plain terminal, an opener that has ended, Needs input, reopening the right session, changing `agents.workerTabs` while a worker runs, Esc in the worker window, nonzero exit, resume, closing output, closing an idle card and counting once on quit.
- Check manually with the keyboard and a screen reader in a narrow window. Enable two CLIs, inspect all three marks and have one CLI open a worker with a tab while you are midway through typing. Check focus and the draft, then answer a prompt in the worker window, turn on `Show worker tabs` and answer in the tab. Swap roles, open a headless worker, view output after exit, close the tab and follow up with `send`. Close the card and check that the opener receives exactly one end result. Try Quit with one session with a holder and one without.

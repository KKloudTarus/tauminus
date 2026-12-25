## CLI-specific code

Put the new trait in `app/ports.rs` and its implementations in `agents/adapter/`. Use `BoxFuture` from `app/ports.rs:1301` (from code). See [`model.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/model.md) for `AgentEvent`. Each launch has its own adapter that holds the connection. Use `LaunchCtx` and `LaunchParts` at launch and `Hook` and `HookReply` for each hook. The app can recreate the adapter from the reference when it reconnects to a session.

```rust
pub struct LaunchCtx {
    pub session: SessionId,
    pub host: HostRef,
    pub folder: String,
    pub program: String,
    pub helper: String,
    pub user_args: Vec<String>,
    pub intro: String,
    pub task: Option<String>,
    pub headless: bool,
    pub resume: Option<String>,
}

pub struct LaunchParts {
    pub args: Vec<String>,
    pub env: Vec<(&'static str, String)>,
    pub files: Vec<(String, Vec<u8>)>,
    pub task_in_args: bool,
}

pub struct Hook {
    pub event: String,
    pub payload: serde_json::Value,
    pub env: std::collections::BTreeMap<String, String>,
}

pub struct HookReply {
    pub event: Option<AgentEvent>,
    pub stdout: String,
}

pub enum Delivery { Delivered, Hold }

pub trait AgentAdapter: Send + Sync {
    fn launch<'a>(&'a self, ctx: &'a LaunchCtx)
        -> BoxFuture<'a, Result<LaunchParts, String>>;
    fn hook(&self, hook: &Hook, intro: &str, held: &[String])
        -> Result<HookReply, String>;
    fn deliver<'a>(&'a self, text: &'a str)
        -> BoxFuture<'a, Result<Delivery, String>>;
    fn install_files(&self) -> Vec<(String, Vec<u8>)> { Vec::new() }
}
```

- `launch` takes the selected program, the actual working directory, the helper, the intro and the task with its marker, if any. It returns arguments in the order the CLI requires. A subcommand such as `exec` or `run` goes immediately after the executable, before the New agent options. The `--headless` flag sets `headless` to `true` to select one-shot mode. `resume` is `None` on the first turn and holds the conversation reference on subsequent turns.
- `user_args` contains the words after `--`. The adapter can read them if the CLI needs to create a conversation first, as Amp does. The app still appends them at the end. Files contain only code or configuration. If the TUI has its own server, the adapter starts it and creates the conversation at this step. Use the app's I/O port to run the program and connect the channel on the right host. The names in `files` are paths relative to the private launch directory selected by `session`. The app finishes writing the files before it spawns the process. When creating the adapter, pass it a function that takes an `AgentEvent` so stream events follow the same path as hook events.
- Cursor and Droid write the final answer only to the transcript. For these two CLIs the helper reads the file at the path in the payload on the machine running the CLI and sends it along.
- `hook` reads the payload, updates the connection if the CLI sends a new address and returns at most one event along with stdout for the helper. An unrelated hook returns `None` and an empty string. A `SessionStart` caused by compaction returns the intro again without changing state. On `Started`, the app saves the reference. In the check window the adapter tells the UI separately when it sees the test prompt enter the CLI, even if the shared event is only `Working`. For streaming APIs the adapter translates equivalent events directly.
- In a TUI, `deliver` passes the text on even when the CLI is busy. `Delivered` means the write succeeded or the API accepted the text. Return a specific error if the channel is missing, the API refuses the text or the connection drops. Return `Hold` in a TUI only when the CLI must wait for the end-of-turn hook to receive messages. This includes Pi and Oh My Pi while busy. The app then appends the texts to `held` in order. At the hook that accepts messages, the adapter joins them with LF, keeps each marker and returns them on stdout in the CLI's API format. The app removes the delivered messages from `held` when the end-of-turn hook returns stdout containing them. Other hooks leave the messages in place. If the CLI is idle, it needs another turn before this hook runs.
- `install_files` describes the files to install once when the user enables the integration. Preserve the user's other files. If the vendor requires an extension installation command, run it in the check window. The plugin runs only for launches with an adapter. The endpoint is also available in a plain shell. The global hook files also run in a plain shell, because every local terminal has `TAUMINUS_HELPER`. The app knows how it launched each session. If the session was not launched with the adapter of the CLI named in the hook, the app ignores the event and replies with an empty `stdout`.

## Shared code

- The registry maps each `AgentCli` to its adapter constructor and records whether it can run as a TUI worker, run as a headless worker and call commands. `AgentCli::command()` returns `Option<&'static str>` (`domain/agent_launch.rs:90`, from code). The intro lists only CLIs that have a command, are installed and enabled, and can run as workers. Include the available modes. Neither the version nor the check result determines which CLIs can open.
- The app gives every local terminal the environment from [`protocol.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/protocol.md), including terminals where the user types the CLI by hand. A hand-typed CLI gets no adapter, wrapper, hook or intro. New agent selects the program, Settings and mode, checks the words after `--` with the same `check_args` as saved arguments, appends them unchanged and then merges `LaunchParts`. A flag that the app or the permission mode owns is refused. If `task_in_args` is `false`, call `deliver` once when the connection is ready. Run it outside the hook call so stdout reaches the CLI in time. If the first task cannot be delivered, report a launch error and close the terminal just created.
- When delivery to an `idle` agent succeeds, the app immediately sets `CallState` to `working`. For a headless worker the app calls `launch` for the next turn after the previous process exits. It uses the same `held` while busy and keeps each marker when joining messages with LF. If the CLI cannot resume a headless turn, `send` returns `cannot_receive`.
- `read` gets the screen directly from the session as described in [`model.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/model.md). The adapter does not read the screen, add hooks or watch transcripts to report progress.
- The app adds the marker exactly once to each task, message and result. The adapter only wraps it in the vendor's format. The app keeps state, implements `wait`, handles PTY exit and saves the reference. A plugin receives messages directly through a private socket or pipe it opens for the current user. It reports the address in the opening hook and calls the CLI's API as soon as the app writes there. Do not simulate keystrokes.
- Configuration files contain only the integration settings. The program may show the task and answer in the terminal. Keep argv, sensitive environment variables and payloads out of logs. Use JSON and TOML serializers, including for paths with spaces.

## Headless workers

- Each turn uses the same terminal launch path, holder, environment, Settings, folder and worktree as the TUI. The adapter gets the reference for the next turn from the CLI's hook or output. The app takes the answer from the current turn's hook if available, otherwise from the output. Process exit determines the turn's single result as described in [`model.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/model.md). The CLI handles actions that need permission and cannot ask the user.
- Claude Code uses `claude -p <task>` and `claude -p --resume <id> <text>`. Do not supply a new `--session-id` on resume. Codex uses `codex exec <task>` and `codex exec resume <id> <text>`. Both take the task through argv. The inbox and queue channels below are for the TUI.
- On Windows (measured), Codex 0.179.0 ran `SessionStart` and `Stop` with `-c hooks.<Event>` and a `hooks.state` containing `trusted_hash` from `hooks/list`. Both `exec` and `exec resume <id>` ran with `--json --skip-git-repo-check`, exited with 0 and returned the same `session_id`. On the second turn `Stop.last_assistant_message` repeated the previous answer exactly even though the prompt did not contain it.
- On Windows (measured), OpenCode 2.6.3 with `opencode/deepseek-v4.1-flash-free` returned `sessionID` and `part.text` in the `text` event from `opencode run --format json`. The `run --session <id> --format json` turn repeated the previous answer exactly with the same id. Both runs exited with 0 and produced `step_finish` with `reason: "stop"`. The plugin hook remains unconfirmed. The app takes the answer from the output.

## Claude Code and Codex in the TUI

These fields come from Claude Code 2.1.355 and Codex 0.179.0 on Windows 11 (measured). The CLI reference is `session_id`. Each new `SessionStart` updates it. For `SessionStart`, replace `<text>` with the escaped intro and return exactly this one line.

```json
{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"<text>"}}
```

| Claude Code | Codex | Result |
| --- | --- | --- |
| `SessionStart` | `SessionStart` | `Started(session_id)` and the intro, except for `source: "compact"`. |
| `UserPromptSubmit` | `UserPromptSubmit` | `Working`. Use `prompt` to check the test task. |
| `Stop` | `Stop` | `Stopped(Finished, last_assistant_message)`. A missing field gives `None`. |
| `Interrupt` | `Interrupt` | `Stopped(Esc, None)`. Claude Code also fires this hook when the user denies permission, with `reason` set to `permission_denied` (measured). |
| `StopFailure` | `event_msg` with `payload.type` set to `task_complete` and `payload.error` present | `Stopped(Error(detail), None)`. Claude uses `error` and Codex uses `payload.error.message`. |

Claude uses `--settings` with a file private to the launch. It contains the hooks and allow rules in [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md). On each hook read `CLAUDE_CODE_MESSAGING_SOCKET` and `CLAUDE_CODE_MESSAGING_TOKEN` again through `--env`. Strip the `uds:` prefix from the address if present. Write these two JSON lines, each ending in LF. Keep the token only in memory. Claude sends no acknowledgement, even when inbox policy holds the message (measured).

```
{"type":"auth","token":"<token>"}
{"type":"user","message":{"role":"user","content":"<cross-session-message from-name=\"19a627af\">\n[tauminus from 19a627af]\nAlso check the tests.\n</cross-session-message>"}}
```

Codex takes the first task as one argument. Supply the hooks in the table through `-c hooks.<Event>=...`. Run `codex app-server` with these same settings, working directory and `CODEX_HOME`. After `initialize` and `initialized`, call `hooks/list` with the working directory in `cwds`. For each of our hooks whose `source` is `sessionFlags`, use `key` and `currentHash` to build one inline `hooks.state` table with a `trusted_hash` per key. Report an error if a hash is missing. Codex first fires `SessionStart` on the first prompt. To catch model errors that have no hook, read new lines at the `transcript_path` supplied by the hook. Take only the errors in the table. Do not replay old lines.

For follow-ups in the TUI, use `codex app-server` in the same home directory. Wait for the `initialize` result before sending `initialized`. Send `thread/queue/add` and check `result.queuedSubmission.id`. The adapter generates a fresh `clientUserMessageId` for the Codex API. It never appears on the Tauminus wire.

```
{"id":1,"method":"initialize","params":{"clientInfo":{"name":"tauminus","title":null,"version":"0.0.0"},"capabilities":{"experimentalApi":true}}}
{"method":"initialized"}
{"id":2,"method":"thread/queue/add","params":{"threadId":"00000000-0000-4000-8000-000000000001","clientUserMessageId":"00000000-0000-4000-8000-000000000011","input":[{"type":"text","text":"[tauminus from 19a627af]\nAlso check the tests."}]}}
```

## Capabilities of the 20 CLIs

The command column says whether the shell can run the helper in the session. A TUI worker needs a way to receive tasks and return answers. A headless worker needs a one-shot mode with an exit code and an answer. “Unknown” means the path has yet to be confirmed. Evidence labels apply only to the vendor's channel. See each CLI file for payloads.

| CLI | TUI worker | Headless worker | Calls commands | TUI input |
| --- | --- | --- | --- | --- |
| [`claude.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/claude.md) | Yes | `claude -p` | Yes | The inbox socket also takes the first task (measured). |
| [`codex.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/codex.md) | Yes | `codex exec` (measured) | Yes | The first task goes through argv, then `thread/queue/add` (measured). |
| [`opencode.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/opencode.md) | Yes | `opencode run` (measured) | Yes | `POST /api/session/<id>/synthetic` with `delivery: "queue"` (measured). |
| [`kilo.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/kilo.md) | Yes | `kilo run --format json` (not checked) | Yes | `POST /session/<id>/prompt_async` (measured). |
| [`crush.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/crush.md) | Yes | `crush run --quiet` (not checked) | Yes | `POST /v1/workspaces/<ws>/agent` (measured). |
| [`copilot.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/copilot.md) | Yes | `copilot -p --silent` (documented) | Yes | `session.send` with `enqueue` (measured). |
| [`grok.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/grok.md) | Yes | `grok -p` (documented) | Yes | Use ACP `session/prompt` if New agent starts a leader (1.x). The hook path uses argv first, then `Stop` (2.x, measured). |
| [`qwen.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/qwen.md) | Yes | `qwen --output-format text` (documented) | Yes | Qwen accepts one `submit` line at a time through `--input-file` (measured). |
| [`gemini.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/gemini.md) | Yes | `gemini -p` (documented) | Yes | Use `--prompt-interactive`, then return `decision: "deny"` and `reason` at `AfterAgent` (measured). |
| [`cline.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/cline.md) | Yes | `cline --json` (not checked) | Yes | The first task goes through argv. The plugin calls `queue_message` (measured). |
| [`amp.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/amp.md) | Yes (not checked) | `amp threads continue <id> -x` (documented) | Yes | Create the thread first. The plugin calls `appendUserMessage` (documented). |
| [`auggie.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/auggie.md) | Yes (not checked) | `auggie -p` (documented) | Yes | The extension calls `sendMessage` with `followUp` (from code). |
| [`cursor.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/cursor.md) | Yes (not checked) | `cursor-agent -p` (documented) | Yes | The first task goes through argv. Then `stop` returns `followup_message` (documented). |
| [`droid.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/droid.md) | Yes (not checked) | `droid exec` (measured) | Yes | The first task goes through argv and later messages through `Stop` (documented). |
| [`pi.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/pi.md) | Yes | `pi -p` (documented) | Yes | The extension calls `sendMessage` when idle and delivers through `agent_before_settle` when busy (measured). |
| [`oh-my-pi.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/oh-my-pi.md) | Yes | `omp -p` (documented) | Yes | The extension calls `sendMessage` when idle and delivers at turn end when busy (measured). |
| [`goose.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/goose.md) | No | `goose run` (documented) | Yes | No end hook or channel for delivering content to the session (from code). |
| [`kiro.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/kiro.md) | No | `kiro-cli chat --no-interactive` (documented) | Yes | `Stop` accepts messages but lacks the answer (documented). |
| [`hermes.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/hermes.md) | Yes (not checked) | `hermes chat --oneshot -q` (documented) | No | `prompt.submit` and `message.complete` were tested separately on the gateway (measured). |
| [`aider.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/cli/aider.md) | No | `aider --message` (documented) | No | No shell tool or input channel (from code). |

## Qwen input channel

The app creates an empty `in.jsonl` in the session's private directory and passes `--input-file <path>`. Qwen skips content already present when it starts watching (from code). After the `SessionStart` hook, the adapter appends one JSON line ending in LF for each task or message. It writes only `submit` and uses a JSON encoder for `text`. The app deletes the file when the session ends.

```json
{"type":"submit","text":"[tauminus from 19a627af]\nAlso check the tests."}
```

## Required tests for each adapter

- Compare argv, environment and files with the New agent fixture with the integration off and on. Both cases include the shared local terminal environment. Check the working directory, Unicode, quotes, empty arguments and that the intro and marker each appear exactly once. Check that configuration files and debug output contain no content or credentials. For Qwen, check that the input file is private, multiline text stays in one `submit` and closing the session deletes the file.
- Replay real payloads with private data removed. Compare `AgentEvent`, stdout, answers, errors, Esc, conversation changes and unknown hooks. Unsupported paths must return the right error or emit no event.
- Use a fake CLI to test opening a worker, receiving a task, sending while idle, busy and asking, preserving a draft, delivering several messages through a hook, losing the channel and closing. Check all three Settings marks against evidence from the CLI. Where the CLI lacks a capability, check that the corresponding mark stays empty.
- For headless runs, check subcommand placement, hooks and output, zero and nonzero exit codes, one notice per turn, resume with the same id, held messages and the error when resume is unavailable.
- Run the same launch through the real helper and endpoint. For CLIs that can only call commands, check `ls` and `wait`. For CLIs that cannot call commands, check that commands are not advertised. Test installing files twice and preserving any existing user files.

This file defines the helper commands and wire protocol, and line numbers refer to commit c0054f7f.

## Endpoint and caller

- Windows uses `\\.\pipe\tauminus-agent-<32 random hex digits>` with ACL `O:<user SID>D:P(A;;FA;;;<user SID>)(A;;FA;;;<logon SID>)` and rejects network clients.
- Unix uses the socket `$HOME/.tauminus/run/<key>.sock` in a directory owned by the user. The directory mode is `0700` and the socket mode is `0600`. Reuse the key after reopening the app. It is the first 8 hex digits of the SHA-256 of the data folder path. Add a per-machine directory on Linux with a shared home. On SSH, the holder listens there with its ID as the key and forwards bytes to the app. Report an error if the socket cannot open.
- The user installs the `tauminus` command on `PATH` once in Settings. In every local terminal, including a plain shell, the app sets `TAUMINUS_HELPER` to the absolute path, `TAUMINUS_ENDPOINT` to the address on the machine running the CLI and `TAUMINUS_SESSION` to `SessionId::hex()` (32 lowercase hex digits). Keep the name `tauminus-guard` for the holder binary.
- The helper copies `TAUMINUS_SESSION` into `session`. The app trusts this value and looks up the open session even if it has no `AgentNode`. Processes in the same terminal call as the same caller. Any process running as the same user that knows the session can do this.
- The agent `id` is the first 8 hex digits of the existing launch token in `plain:<token>` at `domain/runtime.rs:42` (from code). On collision, `ls` and results use all 32 hex digits for the colliding IDs. Accept both unique short IDs and full IDs. The app still names the tab. The `cli` is a command name such as `claude` or `codex`.

A CLI typed by hand in a plain shell can run every command. Its workers belong to that terminal session. The CLI has no incoming message channel, so the orchestrator gets results through `wait` and `read`. A `send` to that terminal ID returns `cannot_receive`.

## One call

Each connection carries one request and one reply. Each direction carries one UTF-8 JSON object ending in LF, at most 1,048,576 bytes including the LF after escaping. Bound the read before parsing. On overflow, return `too_large` and close. If the helper detects this before sending, print the error as for exit 1. This rule covers both `ls` and `read`. The examples below show the request, reply and stdout in order. The helper adds a final LF if missing. The `hook` command writes exactly the bytes returned.

```
tauminus ls
tauminus start <cli> [--headless] [--worktree[=<name>]] <task> [-- <arg>...]
tauminus wait [<id>]
tauminus read <id>
tauminus send <id> <text>
tauminus stop <id>
tauminus guide
tauminus hook <cli> <event> [--env <name>]...
```

Each of `task` and `text` is one argument. A single `-` stands for all of stdin as UTF-8, preserving line breaks. For `start`, the helper takes `folder` from its own absolute cwd. The folder must be readable as a UTF-8 string. Without `--worktree`, use that exact directory even outside a project. The `args` are the words after `--`, in order, including empty words. The CLI handles them. For a syntactically invalid worktree name, the helper prints the `start` usage line and exits with 64.

## ls

```
{"v":1,"op":"ls","session":"4f1c09a27be3d8560f1e2d3c4b5a6978"}
{"v":1,"agents":[{"id":"19a627af","cli":"opencode","state":"working","elapsed":"4m","parent":"4f1c09a2"},{"id":"78ef105c","cli":"codex","state":"idle","parent":"19a627af"}]}
19a627af opencode working 4m parent=4f1c09a2
78ef105c codex idle parent=19a627af
```

This example starts in a plain shell. OpenCode is a worker of terminal `4f1c09a2` and opens Codex. For a plain shell, `parent` and the sender line use the first 8 hex digits of `SessionId::hex()`. On collision, use all 32 as for agent IDs. The shell has no agent row of its own in `ls`. A CLI typed by hand still appears in the UI under ADR 0051.

Each agent in `AgentCalls` on the caller's own host gets a line (#1189), including the caller if listed and any `ended` agents whose results are still held. With no opener, `parent` is `null` and stdout omits `parent=`. With no rows, stdout is empty. For a turn in progress, `elapsed` is the time since it began, for example `46s` or `4m`. Omit the time if the start is unknown. Neither `ls` nor `wait` includes screen content.

## start

```
{"v":1,"op":"start","session":"4f1c09a27be3d8560f1e2d3c4b5a6978","cli":"codex","headless":true,"folder":"/src/shop","task":"Review cart.js","args":["--model","gpt-6.1-sol"],"worktree":"cart"}
{"v":1,"id":"78ef105c","state":"opening"}
78ef105c opening
```

The flag `--headless` sends `headless: true` to run the CLI in one-shot mode. If the field is absent, the app opens the TUI in its own terminal. If the CLI lacks the chosen mode, the app returns `cli_unavailable`. Omit `worktree` without `--worktree`. The bare `--worktree` flag sends `true` and `--worktree=cart` sends `"cart"`. Use `args: []` for no extra arguments. Return immediately for command syntax errors, disabled or missing CLIs, errors reading limits and exceeded limits. After `opening`, a failure in Git, launch or initial task delivery leads to `ended` with `reason: "error"` and `detail`. This includes Git errors for an existing name, folder or branch. The orchestrator gets the result as described in [model.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/model.md).

## Worktree for a launch

- Use the saved project on the host that contains the repo of `folder`. Identify it through Git, including when the cwd is a subdirectory of the repo or another checkout of the project. Report an error unless exactly one project matches. Before creation, get the OID with `git rev-parse --verify HEAD^{commit}` in `folder`. On the worker launch path, replace `HEAD` at `app/projects/worktrees/checkout.rs:73` with this OID. Other creation paths still use `HEAD`.
- Use `valid_task_name` at `domain/agent_orchestration/request.rs:58` (from code). Names have 1 to 64 ASCII characters. Start with a letter or digit. The rest may also include `-` and `_`. With no name, take the first 8 hex digits of the worker token. For a duplicate name, return the creation function's error. For project `/src/shop` and name `cart`, the branch is `task/cart` and the checkout is `/src/shop-task-cart`. Use the creation path that skips setup. Open at the checkout root.
- After successful creation, keep the path, branch and original OID in memory. Check once at the checkout when the worker becomes `ended`. A headless process exit ends only a turn, so the checkout stays for the next turn. The branch must still be the one created, `HEAD` must equal the original OID and the existing check `task_checkout_is_clean` at `app/git_changes.rs:501` must report a clean checkout. It runs `git status` with `--untracked-files=all`, `--ignored` and `--ignore-submodules=none`, so a checkout that holds only ignored files, such as `.env` or installed packages, stays too. If all checks pass, run `git worktree remove -- <path>` from the project. Only on success run `git update-ref -d refs/heads/task/<name> <oid>`. Git deletes the ref only if it still points to that commit. Never use `--force`.
- Stop at any change, error or uncertainty. Report the remaining path and branch in the final result. If only the directory was removed, report the remaining branch and the error. Leave everything in place on loss of contact or restart. The project shows checkouts that still match the task pattern. Git still manages the branch even if the checkout was renamed or detached.

## wait

```
{"v":1,"op":"wait","session":"4f1c09a27be3d8560f1e2d3c4b5a6978","id":"78ef105c"}
{"v":1,"id":"78ef105c","state":"idle","reason":"finished","answer":"Tests pass."}
[tauminus from 78ef105c]
finished
Tests pass.
```

With an ID, return as soon as the state is neither `opening` nor `working`. Without an ID, consider direct workers in those two states at call time and return the result of the first to leave that set. The `asking` state also makes the command return. The same request with an ID above can receive this reply and print two lines.

```
{"v":1,"id":"78ef105c","state":"asking","elapsed":"46s"}
[tauminus from 78ef105c]
asking 46s
```

Use the following results when no worker in the default set is busy or when 50 seconds elapse.

```
{"v":1,"op":"wait","session":"4f1c09a27be3d8560f1e2d3c4b5a6978"}
{"v":1,"result":"none running"}
none running
```

```
{"v":1,"op":"wait","session":"4f1c09a27be3d8560f1e2d3c4b5a6978"}
{"v":1,"result":"still running"}
still running
```

On a 50-second timeout for a specific ID, add `id`, `state` and, if known, `elapsed` to the `still running` reply. For example, stdout shows `still running` followed by a line reading `working 4m`. The question and choices are in `read`.

A stop result for one agent uses the message format in [model.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/model.md). For `asking` or `idle` without a reason yet, omit `reason` and `answer`. Line two gives the state and adds the time if the agent is asking and the turn start is known. When the agent ends, include the latest answer if still available. After a reconnect, if the worker's turn may have ended unseen, line two is `unknown` (#1189). Print any `detail`, `path` or `branch` as in that format. The reply's `answer` is the displayed portion, including the line explaining how to read the rest if cut.

## read

Every CLI uses the same request, both TUI and headless. The app checks the state on receipt. For `idle` or `ended`, the app returns `kind: "answer"`. The helper prints the latest answer still in memory verbatim. Return `no_answer` if there is none.

```
{"v":1,"op":"read","session":"4f1c09a27be3d8560f1e2d3c4b5a6978","id":"78ef105c"}
{"v":1,"kind":"answer","answer":"Tests pass."}
Tests pass.
```

For `opening`, `working` or `asking`, the app returns `kind: "screen"`. The first line of stdout shows the state and the time since the turn began if known. The remaining lines contain the current screen text as specified in [model.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/model.md). For `asking`, include the question and choices.

```
{"v":1,"op":"read","session":"4f1c09a27be3d8560f1e2d3c4b5a6978","id":"78ef105c"}
{"v":1,"kind":"screen","state":"working","elapsed":"4m","screen":"Checking cart.js\n$ npm test"}
working 4m
Checking cart.js
$ npm test
```

If the screen has no text yet, `screen` is `""` and stdout contains only the first line. If the screen cannot be read, return `failed` with the cause. Once a new turn starts, `read` shows only the screen even if the previous notice included a line explaining how to read the full answer.

## send

```
{"v":1,"op":"send","session":"4f1c09a27be3d8560f1e2d3c4b5a6978","id":"78ef105c","text":"Also check the tests."}
{"v":1,"result":"delivered"}
delivered
```

If the target is `idle`, the app switches it to `working` immediately on successful delivery. The next `wait` waits for the new turn and `read` returns that turn's screen. For an idle headless worker, the app runs the CLI again with the same conversation and worker ID. If the CLI cannot resume, return `cannot_receive`.

For a running headless worker or a TUI that receives only through an end-of-turn hook, the reply is `{"v":1,"result":"held until its turn ends"}` and stdout is `held until its turn ends`. The app delivers the held text when the process exits or that hook runs. The result `delivered` means the text reached the CLI's channel. The CLI may still have to process it. Report an error if there is no channel or the channel returns an error.

## stop

```
{"v":1,"op":"stop","session":"4f1c09a27be3d8560f1e2d3c4b5a6978","id":"78ef105c"}
{"v":1,"result":"stop requested"}
stop requested
```

The command asks the app to close the session as it would close a terminal. Workers opened by that agent keep running. For a headless worker, `stop` or closing the card ends the worker even when `idle`. The app closes any remaining process first. Return `not_running` if the worker has ended or its terminal has yet to open. Send the end message only on confirmation.

## guide

The helper sends no request and there is no wire reply. Stdout matches `guard/guide.txt` in [agent-text.md](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md) verbatim. Exit with 0 even when the app is closed.

## Internal hook

The helper reads the JSON payload from stdin. Use the command name for `cli` as in `start`. The `--env` option copies named variables that have values into `env`. In this example with `tauminus hook codex Stop` and a shortened payload, stdout is empty.

```
{"v":1,"op":"hook","session":"c138aff5f82449babb5e7c38f12d63e3","cli":"codex","event":"Stop","payload":{"session_id":"00000000-0000-4000-8000-000000000001","turn_id":"t1","last_assistant_message":"Tests pass."},"env":{}}
{"v":1,"stdout":""}
```

The session adapter translates `event` and `payload` and builds `stdout` for the CLI. For `SessionStart` on Claude and Codex, the helper prints JSON with `hookSpecificOutput.hookEventName` set to `SessionStart` and `hookSpecificOutput.additionalContext` set to the intro. An end-of-turn hook can return held text in the CLI's format. Stay silent on hook failure or if the app is absent. Always exit with 0.

## Errors and exit codes

```
{"v":1,"error":{"code":"depth","message":"This agent is 2 levels deep. The limit is 2."}}
This agent is 2 levels deep. The limit is 2.
(depth)
```

| Exit | What the helper prints |
|---|---|
| 0 | Print stdout as above, including `still running` and a wait result reporting a worker error. |
| 1 | For app errors, print `message` then `(code)` to stderr as in the example. For I/O errors or a broken reply, print the cause to stderr. |
| 64 | For syntax errors, print the corresponding usage line to stderr. For `--worktree=`, print `Write the name after =, for example --worktree=login, or use --worktree alone.` |
| 69 | For missing environment variables, print `not in a Tauminus terminal` to stderr. For an unreachable endpoint or lost connection, including SSH, print `Tauminus is not running.` |

| Code | When to use it |
|---|---|
| `version`, `unknown_op`, `invalid`, `too_large` | Wrong `v`, unknown op, invalid JSON or field, or a line over 1 MiB. |
| `not_in_session`, `not_found`, `ambiguous` | No running caller session, missing target or a short ID collision. |
| `cli_unavailable`, `config`, `depth`, `children` | The CLI cannot open, configuration is invalid, depth is exceeded or `max_children` leaves no room. |
| `no_answer`, `cannot_receive`, `not_running`, `failed` | No answer, no receiving channel, no session to close or a failed operation. Give the specific cause in `message`. |

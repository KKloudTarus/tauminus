| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Kiro CLI 3.14.0 V3 (documented). Only the hook command was tested on Windows 11. | No | Yes (documented) | Yes (documented) | `Stop` accepts messages but lacks the answer. |

## TUI launch

The user runs `kiro-cli chat --v3` or adds `--resume-id <id>`. Install `~/.kiro/hooks/tauminus.json` once. Use `TAUMINUS_HELPER` from [`protocol.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/protocol.md).

```json
{"version":"v1","hooks":[
 {"name":"tauminus-start","trigger":"SessionStart","matcher":{"session_type":["main"]},
  "action":{"type":"command","command":"<guard SessionStart>"},"timeout":10},
 {"name":"tauminus-prompt","trigger":"UserPromptSubmit",
  "action":{"type":"command","command":"<guard UserPromptSubmit>"},"timeout":10},
 {"name":"tauminus-ask","trigger":"PermissionRequest",
  "action":{"type":"command","command":"<guard PermissionRequest>"},"timeout":10},
 {"name":"tauminus-stop","trigger":"Stop",
  "action":{"type":"command","command":"<guard Stop>"},"timeout":10}
]}
```

Replace each `<guard E>` with the Windows or Unix line below, changing `Stop` to the trigger name. Escape the command for JSON.

```
powershell.exe -NoProfile -Command "if (Test-Path Env:TAUMINUS_HELPER) { if (Test-Path -LiteralPath (Get-Content Env:TAUMINUS_HELPER)) { & (Get-Content Env:TAUMINUS_HELPER) hook kiro-cli Stop } }; exit 0"
/bin/sh -c 'if [ -x "$TAUMINUS_HELPER" ]; then "$TAUMINUS_HELPER" hook kiro-cli Stop; fi; exit 0'
```

## Headless launch

The [Kiro CLI command reference](https://kiro.dev/docs/cli/reference/cli-commands/) describes `kiro-cli chat --no-interactive "<task>"` (documented). Read the first answer from stdout. Use `kiro-cli chat --no-interactive --resume-id <session_id> "<text>"` when the hook supplies the id. Report an error if the id is missing.

## Events

| CLI event and field | App event |
| --- | --- |
| `SessionStart.session_id` | `Started(session_id)`. Print the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md) unchanged. |
| `UserPromptSubmit.prompt` | `Working`. Leave stdout empty. |
| `PermissionRequest.tool_input` | `Asking`. Leave stdout empty. |
| `Stop.session_id` | `Stopped(Finished, None)` in the TUI. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

Kiro provides this example (documented).

```json
{"hook_event_name":"Stop","cwd":"/current/working/directory","session_id":"abc123-def456-789"}
```

## Message delivery

`deliver` returns `Hold`. At `Stop`, join all held messages in order with LF, keep each marker and print one object on stdout. An idle agent must wait for another turn. If there are no messages, write no bytes.

```json
{"decision": "block", "reason": "[tauminus from 19a627af]\nCheck A.\n[tauminus from 78ef105c]\nCheck B."}
```

## Behaviour

Global hooks also run outside the app. `Stop` lacks the answer. Kiro may move hook output longer than 3,000 characters to a file (documented).

## Tests and open questions

Run inside and outside the app to check the environment and Unicode. Send two messages with a draft present and try Esc. Check `SessionStart` with `--no-interactive`, then resume the correct id.

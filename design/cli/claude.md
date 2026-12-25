| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Claude Code 2.1.355, Windows 11 build 26300, Haiku and a mock model (measured) | Yes | Yes (documented) | Yes | The inbox socket also takes the first task. |

## TUI launch

Run `claude --session-id <uuid> --settings <dir>/claude.json`. On reopening, replace `--session-id` with `--resume`. Use the shared environment. In `claude.json`, replace `<helper>` with the absolute path. On Unix keep only the Bash group. `SessionStart` prints `{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"<intro>"}}` with the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md).

```json
{"permissions":{"allow":["Bash(tauminus ls *)","Bash(tauminus wait *)","Bash(tauminus read *)","Bash(tauminus guide *)","PowerShell(tauminus ls *)","PowerShell(tauminus wait *)","PowerShell(tauminus read *)","PowerShell(tauminus guide *)"]},"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"<helper>","args":["hook","claude","SessionStart","--env","CLAUDE_CODE_MESSAGING_SOCKET","--env","CLAUDE_CODE_MESSAGING_TOKEN"]}]}],
"UserPromptSubmit":[{"hooks":[{"type":"command","command":"<helper>","args":["hook","claude","UserPromptSubmit","--env","CLAUDE_CODE_MESSAGING_SOCKET","--env","CLAUDE_CODE_MESSAGING_TOKEN"]}]}],
"Stop":[{"hooks":[{"type":"command","command":"<helper>","args":["hook","claude","Stop","--env","CLAUDE_CODE_MESSAGING_SOCKET","--env","CLAUDE_CODE_MESSAGING_TOKEN"]}]}],
"StopFailure":[{"hooks":[{"type":"command","command":"<helper>","args":["hook","claude","StopFailure","--env","CLAUDE_CODE_MESSAGING_SOCKET","--env","CLAUDE_CODE_MESSAGING_TOKEN"]}]}],
"Interrupt":[{"hooks":[{"type":"command","command":"<helper>","args":["hook","claude","Interrupt","--env","CLAUDE_CODE_MESSAGING_SOCKET","--env","CLAUDE_CODE_MESSAGING_TOKEN"]}]}]}}
```

## Headless launch

The [CLI reference](https://code.claude.com/docs/en/cli-reference) describes `claude -p "<task>"` followed by `claude -p --resume <session_id> "<text>"` (documented). Keep `--settings` to get `SessionStart.session_id` and `Stop.last_assistant_message`. If the answer is missing, read stdout. `claude -p` prints nothing until it finishes (measured).

## Events

| CLI event and field | App event |
| --- | --- |
| `SessionStart.session_id` | `Started(session_id)`. When `source` is `compact`, return only the intro. |
| `UserPromptSubmit.prompt` | `Working`. |
| OSC 7501 `working`, `blocked` | The agent starts working or asks for input, respectively. |
| `Stop.last_assistant_message` | `Stopped(Finished, last_assistant_message)`. |
| `Interrupt` | `Stopped(Esc, None)` both when the user presses Esc and when the user denies permission (measured). |
| `StopFailure.error` | `Stopped(Error(error), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This excerpt comes from the session start payload (measured).

```json
{"session_id": "00000000-0000-4000-8000-000000000003", "hook_event_name": "SessionStart", "source": "startup", "model": "claude-haiku-5-5"}
```

## Message delivery

Read the socket and token from the environment again on each hook. Keep them only in memory. Strip `uds:` if present. Write two UTF-8 lines, each ending in LF.

```
{"type":"auth","token":"<token>"}
{"type":"user","message":{"role":"user","content":"<cross-session-message from-name=\"19a627af\">\n[tauminus from 19a627af]\nAlso check the tests.\n</cross-session-message>"}}
```

## Behaviour

Inbox policy can hold a message without reporting it over the socket (measured). A successful write does not confirm that the model received the message.

## Tests and open questions

Check `UserPromptSubmit.prompt` with a draft present and while waiting for permission. Try sending again after compaction. Confirm the hooks on two `-p` turns with the same id.

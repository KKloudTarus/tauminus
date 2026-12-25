| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Qwen Code 0.31.1, Windows 11, mock model (measured) | Yes | Yes (documented) | Yes | Qwen reads `in.jsonl` (measured). |

## TUI launch

Run `qwen --session-id <uuid> --input-file <dir>/in.jsonl`. Before launch, create the empty file in the session's private directory. Set `QWEN_CODE_SYSTEM_DEFAULTS_PATH=<dir>/defaults.json`. Add the following hooks to `defaults.json` with an absolute helper path using `/`.

```json
{"hooks":{
"SessionStart":[{"hooks":[{"type":"command","name":"tauminus","command":"<helper>","args":["hook","qwen","SessionStart"]}]}],
"UserPromptSubmit":[{"hooks":[{"type":"command","name":"tauminus","command":"<helper>","args":["hook","qwen","UserPromptSubmit"]}]}],
"Stop":[{"hooks":[{"type":"command","name":"tauminus","command":"<helper>","args":["hook","qwen","Stop"]}]}],
"StopFailure":[{"hooks":[{"type":"command","name":"tauminus","command":"<helper>","args":["hook","qwen","StopFailure"]}]}],
"Notification":[{"hooks":[{"type":"command","name":"tauminus","command":"<helper>","args":["hook","qwen","Notification"]}]}]
}}
```

Preserve the fields and hooks from the original path or the default path `C:\ProgramData\qwen-code\system-defaults.json`, `/Library/Application Support/QwenCode/system-defaults.json` or `/etc/qwen-code/system-defaults.json` (from code). Report an error if the file exists but cannot be read or parsed. `SessionStart` prints `{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"<intro>"}}` with the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md).

## Headless launch

`qwen --help` gives `qwen --session-id <uuid> --output-format text "<task>"` followed by `qwen --resume <uuid> --output-format text "<text>"` (measured). Use `Stop.last_assistant_message` if available, otherwise read stdout. Resume requires Qwen chat recording.

## Events

| CLI event and field | App event |
| --- | --- |
| `SessionStart.session_id`, including `source: "clear"` | `Started(session_id)`. Compaction returns only the intro. |
| `UserPromptSubmit.prompt` | `Working`. |
| `control_request` on the JSON stream | `Asking` is visible only with streaming enabled. The hook alone cannot report it yet. |
| `Stop.last_assistant_message` | `Stopped(Finished, last_assistant_message)`. |
| `StopFailure.error` | `Stopped(Error(error), None)`. |
| `Notification.notification_type` is `idle_prompt` while a turn is still open | `Stopped(Esc, None)` (not checked). |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged payload (measured).

```json
{"hook_event_name":"Stop","session_id":"1111...","permission_mode":"default","prompt_id":"1111...########0","stop_hook_active":false,"last_assistant_message":"ANSWER(...) w0 w1 END","background_tasks":[],"crons":[]}
```

## Message delivery

After `SessionStart`, append once per message, including the first task. Write one UTF-8 JSON line ending in LF. Delete the file when the session ends.

```json
{"type":"submit","text":"[tauminus from 19a627af]\nCheck A."}
```

## Behaviour

Qwen skips content already present when it starts watching, may combine two lines while busy and also reports `idle_prompt` after `Stop` (measured). Do not use `--json-file` because it records the entire conversation.

## Tests and open questions

Send immediately after the opening hook, then send two messages with a draft present. Check `/clear` and file deletion. Try `--json-fd` on a host with a separate file descriptor to check permission requests.

| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Droid 1.42.0, Windows 11, mock model in `exec`, TUI up to sign-in (measured) | Yes (not checked) | Yes | Yes | The first task goes through an argument, then `Stop`. |

## TUI launch

Run `droid --settings <dir>/droid.json --append-system-prompt "<intro>" "<task>"`. Use the shared environment and the absolute helper path in `droid.json`.

```json
{"hooks":{
"SessionStart":[{"hooks":[{"type":"command","command":"\"<helper>\" hook droid SessionStart"}]}],
"UserPromptSubmit":[{"hooks":[{"type":"command","command":"\"<helper>\" hook droid UserPromptSubmit"}]}],
"Notification":[{"hooks":[{"type":"command","command":"\"<helper>\" hook droid Notification"}]}],
"Stop":[{"hooks":[{"type":"command","command":"\"<helper>\" hook droid Stop"}]}]
}}
```

## Headless launch

The [Droid exec overview](https://docs.factory.com/droid-exec/overview) describes `droid exec -o json "<task>"` followed by `droid exec -o json --session-id <id> "<text>"` (documented). Read `result` and `session_id` from JSON on stdout. `exec` also runs the hooks from `--settings` (measured).

## Events

| CLI event and field | App event |
| --- | --- |
| `SessionStart.session_id` | `Started(session_id)`. |
| `UserPromptSubmit.prompt` | `Working`. |
| `Notification.notification_type` is `permission_prompt` or `elicitation_dialog` | `Asking` (documented). |
| `Notification` with `idle_prompt` during a turn | `Stopped(Esc, None)` (not checked). |
| `Stop.message_id` and `transcript_path` | `Stopped(Finished, answer)`. Find the `type: "message"` line with the matching `id` and join the assistant's `message.content` items of type `text`. Use `None` if the line is missing. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged `exec` payload (measured).

```json
{"session_id":"sample-session","transcript_path":"...","cwd":"...","permission_mode":"auto-low",
 "message_id":"00000000-0000-4000-8000-000000000014","stop_hook_active":true,
 "tool_execution_count":0,"elapsed_time":5571,"hook_event_name":"Stop","session_kind":"user"}
```

## Message delivery

`deliver` returns `Hold`. At `Stop`, join all held messages in order with LF, keep each marker and print one object on stdout. An idle agent must wait for another turn. If there are no messages, write no bytes.

```json
{"decision": "block", "reason": "[tauminus from 19a627af]\nCheck A.\n[tauminus from 78ef105c]\nCheck B."}
```

## Behaviour

Only `decision` and `reason` carry messages into the next turn. If the user interrupts, `Stop` may never run (documented).

## Tests and open questions

Sign in, send two messages with a draft present and check the transcript at `Stop`. Compare `result` across two `exec` turns in the same session.

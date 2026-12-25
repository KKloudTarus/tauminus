| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| cursor-agent 2026.12.23-045d656, Windows 11, help and version only (measured) | Yes (not checked) | Yes (documented) | Yes | The first task goes through an argument, then `stop` (documented). |

## TUI launch

Run `cursor-agent --plugin-dir <dir>/cursor-plugin "<task>"`. Use the shared environment. In `cursor-plugin`, write `.cursor-plugin/plugin.json` containing `{"name":"tauminus","version":"1.0.0"}` and write the following `hooks/hooks.json`.

```json
{"version":1,"hooks":{
 "sessionStart":[{"command":"<call sessionStart>","timeout":10}],
 "beforeSubmitPrompt":[{"command":"<call beforeSubmitPrompt>","timeout":10}],
 "stop":[{"command":"<call stop>","timeout":10}]
}}
```

Replace each `<call E>` with the corresponding command and escape it for JSON. Use the first line on Windows and the second on Unix.

```
powershell.exe -NoProfile -Command "& '<helper>' hook cursor <E>"
'<helper>' hook cursor <E>
```

## Headless launch

`cursor-agent --help` lists `cursor-agent -p --output-format text "<task>"` (measured). To keep the same chat, get the id from `cursor-agent create-chat` and run `cursor-agent --resume <chatId> -p --output-format text "<text>"` for both turns (not checked). Read stdout.

## Events

| CLI event and field | App event |
| --- | --- |
| `sessionStart.conversation_id` | `Started(conversation_id)`. Print `{"additional_context":"<intro>"}`. |
| `beforeSubmitPrompt.prompt` | `Working`. Print `{"continue":true}`. |
| The permission hook is unknown. | No `Asking` event yet. |
| `stop.status` is `completed` | `Stopped(Finished, answer)`. Read `transcript_path` and join the `message.content` items of type `text` in the last assistant message after the last user message. |
| `aborted` or `error` | `Stopped(Esc, None)` or `Stopped(Error(status), None)`. Print `{}`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This transcript line follows the writer's format (from code). No real payload is available yet.

```json
{"role":"assistant","message":{"content":[{"type":"text","text":"…"},{"type":"tool_use","name":"…","input":{}}]}}
```

## Message delivery

`deliver` returns `Hold`. At `stop` with `status: "completed"`, join all held messages in order with LF, keep each marker and print one object on stdout. An idle agent must wait for another turn. If there are no messages, print `{}`.

```json
{"followup_message": "[tauminus from 19a627af]\nCheck A.\n[tauminus from 78ef105c]\nCheck B."}
```

## Behaviour

The path can be null when transcripts are disabled (documented). Return `None` if there is no new answer yet. The text may include reasoning (from code).

## Tests and open questions

Sign in on Windows and send two messages with a draft present. Check whether stdout from `stop` starts a new turn and whether the transcript already contains the final answer. Try `-p` twice on the newly created chat.

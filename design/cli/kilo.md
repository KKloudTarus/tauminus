| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Kilo CLI 7.11.3, Windows 11, mock model (measured) | Yes | Yes (not checked) | Yes | `prompt_async` (measured). |

## TUI launch

In `launch`, run `kilo serve --port <port>` with the shared environment, `KILO_NO_DAEMON=1` and `KILO_SERVER_PASSWORD=<secret>`. Set `KILO_CONFIG_CONTENT={"instructions":["<dir>/tauminus-intro.md"]}`. This file contains the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md) unchanged. Take the URL from the line `kilo server listening on <url>`. Use HTTP Basic with username `kilo`. Call `POST /session` with `{"title":"from tauminus"}`, take `id`, open the SSE stream `GET /event` and run `kilo attach <url> --session <id>` with the same password in the environment.

## Headless launch

`kilo run --help` gives `kilo run --format json "<task>"` followed by `kilo run --session <id> --format json "<text>"` (measured). Read `sessionID` and `part.text` from the `text` event on stdout (not checked). If the id cannot be determined, a follow-up returns an error.

## Events

| CLI event and field | App event |
| --- | --- |
| `POST /session` returns `id` | `Started(id)`. |
| `session.turn.open.properties.sessionID` | `Working`. |
| `permission.asked` or `question.asked` | `Asking`. `permission.replied`, `question.replied` or `question.rejected` returns the agent to `Working`. |
| `session.turn.close.properties.reason` is `completed` | `Stopped(Finished, answer)`. Read `GET /session/<id>/message`. Join the `parts` of type `text` in the last assistant message whose `info.parentID` matches the user message being answered. |
| `interrupted` or `error` | `Stopped(Esc, None)` or `Stopped(Error(detail), None)` with `session.error.properties.error.data.message`. `superseded` does not end the turn. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged CLI payload (measured).

```json
{"type":"session.turn.close","properties":{"sessionID":"ses_example","reason":"completed"}}
```

## Message delivery

Make this call even while waiting for permission. HTTP 204 means the API accepted the command.

```
POST /session/<id>/prompt_async
{"parts":[{"type":"text","text":"[tauminus from 19a627af]\nCheck A."}]}
```

## Behaviour

When busy, Kilo may end the current step to switch to a new prompt (measured). Pressing Esc twice clears the queue even if the TUI still shows the message.

## Tests and open questions

Send with a draft present and a question open. Check whether the question closes. Try one `run --format json` turn to identify the fields, then resume with that id.

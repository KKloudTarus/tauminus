| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Crush 1.2.1, Windows 11, mock model (measured) | Yes | Yes (not checked) | Yes | `POST /v1/workspaces/<ws>/agent`. |

## TUI launch

In `launch`, run `crush server --host tcp://127.0.0.1:<port>` with the shared environment and `CRUSH_SERVER_AUTH_TOKEN=<token>`. Use HTTP Bearer with that token. Use the workspace and session `id` values as `ws` and `sid` respectively. Use a UUID for the client. Open the TUI with the same token and `CRUSH_CLIENT_SERVER=1`. Add no files.

```
GET /v1/health
POST /v1/workspaces
{"path":"<cwd>","client_id":"<uuid>"}
POST /v1/workspaces/<ws>/sessions
{"title":"from tauminus"}
POST /v1/workspaces/<ws>/agent/sessions/<sid>/notes
{"text":"<intro>"}
GET /v1/workspaces/<ws>/events?client_id=<uuid>&session_id=<sid>
crush --host tcp://127.0.0.1:<port> --session <sid>
```

## Headless launch

`crush run --help` gives `crush run --quiet "<task>"` followed by `crush run --quiet --session <sid> "<text>"` (measured). Read the final answer on stdout. Whether `--quiet` prints the id remains unconfirmed. A follow-up returns an error if the id is missing.

## Events

| CLI event and field | App event |
| --- | --- |
| Session creation or SSE `client_session.payload.payload.session_id` when the TUI switches sessions | `Started(sid)`. Follow that session's stream. |
| `message` with `payload.type: "created"` and `payload.payload.role: "user"` | `Working`. |
| `permission_request.description` or `question_batch_request.questions` in `payload.payload` | `Asking`. A `permission_notification` with a result returns the agent to `Working`. |
| `run_complete.payload.payload` | `cancelled` gives `Stopped(Esc, None)`, `error` gives `Stopped(Error(error), None)` and everything else gives `Stopped(Finished, text)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged CLI payload (measured).

```json
{"type":"prompt_queue_changed","payload":{"type":"updated","payload":{
  "session_id":"00000000-0000-4000-8000-000000000004","count":1,"prompts":["ASKMSG"]}}}
```

## Message delivery

Use a fresh Crush `run_id` for each request. HTTP 202 means the API accepted the request.

```
POST /v1/workspaces/<ws>/agent
{"session_id":"<sid>","run_id":"<uuid>","prompt":"[tauminus from 19a627af]\nCheck A."}
```

## Behaviour

A stream without `session_id` receives no permission questions (measured). A prompt sent to another session still runs but does not appear in the TUI being viewed.

## Tests and open questions

Switch sessions with a draft present, then send while the agent is asking for input. Check `run_complete.text` and try `run --quiet` to see whether it gives an id for resume.

| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| OpenCode 2.6.3, Windows 11, mock model (measured) | Yes | Yes | Yes | The `synthetic` API with `delivery: "queue"`. |

## TUI launch

In `launch`, run `opencode serve --stdio --port <port>` in the worker's working directory. Give both the server and the TUI the shared environment and `OPENCODE_PASSWORD=<secret>`. Keep stdin open and take `url` from the first JSON line. Use HTTP Basic with username `opencode` and keep the secret in memory. Make the two API calls below, using `data.id` from the first response for the second request. Open the SSE stream `GET /api/event`, then run `opencode --server <url> --session <id>`. Add no files.

```
POST /api/session
{"id":"ses_<hex>","location":{"directory":"<cwd>"}}
PUT /api/experimental/session/<id>/instructions/entries/tauminus
{"value":"<intro>"}
```

## Headless launch

`opencode run --help` and the two turns in [`adapters.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/adapters.md) confirm `opencode run --format json "<task>"` followed by `opencode run --session <id> --format json "<text>"` (measured). Read `sessionID` and `part.text` from the `text` event on stdout.

## Events

| CLI event and field | App event |
| --- | --- |
| `POST /api/session` returns `data.id` | `Started(id)`. |
| `session.execution.started` or `session.inbox.delivered` with `data.sessionID` | `Working`. |
| OSC 7501 `working`, `blocked` | The agent starts working or asks for input, respectively. |
| `session.execution.succeeded.data.sessionID` | `Stopped(Finished, answer)`. Read `GET /api/session/<id>/message?order=desc`. Join the `content` items of type `text` in the last assistant message with `finish: "stop"` in the turn that just ended. |
| `session.execution.interrupted` or `session.execution.failed` | `Stopped(Esc, None)` or `Stopped(Error(detail), None)` with the error from the `idle` item. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged CLI payload (measured).

```json
{"id":"evt_2ac26d38f...","created":1798184555407,"type":"session.inbox.delivered",
       "data":{"sessionID":"ses_example","inboxID":"msg_tm00000001"},
       "durable":{"aggregateID":"ses_example","seq":4,"version":1}}
```

## Message delivery

Use this call for the first task too. Supply a fresh id as required by the OpenCode API. HTTP 200 means the API accepted the message.

```
POST /api/session/<id>/synthetic
{"id":"msg_<hex>","text":"[tauminus from 19a627af]\nCheck A.","description":"Message from 19a627af","delivery":"queue"}
```

## Behaviour

Closing stdin makes the server exit with 0 (measured). Without `--stdio` the shell may see the password. The TUI shows only `description`.

## Tests and open questions

Close the app while the holder stays alive, then reopen it and try sending. Check that the server is still running and the TUI is still connected to the right session. Try two messages with a draft present.

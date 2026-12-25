| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Hermes tag 1.1.1, Python 3.14, Windows 11, mock model (measured) | Yes (not checked) | Yes (documented) | No | The gateway accepts `prompt.submit`. |

## TUI launch

Run `hermes gateway attach --start --timeout 60`. When `state` is `ready`, open a WebSocket to `url` with `protocols` from the reply. The ticket is single-use. Keep it only in memory. Send the RPC below, then open `hermes --cli --resume <stored_session_id>`. Use `session_id` for RPC. Keep `HERMES_HOME` and the shared environment. Add no files.

```json
{"jsonrpc":"2.0","id":1,"method":"session.create","params":{"request_id":"<hex>","source":"cli","cwd":"<folder>"}}
```

## Headless launch

`hermes chat --help` gives `hermes chat --oneshot -q "<task>"` followed by `hermes chat --oneshot --resume <id> -q "<text>"` (measured). Read the answer from stdout and take the session id that Hermes prints on exit. Report an error on follow-up if the id is missing.

## Events

| CLI event and field | App event |
| --- | --- |
| `session.create.result.session_id` | `Started(session_id)`. |
| `message.start.payload.user_text` | `Working`. |
| `approval.request` or `clarify.request` with `payload.prompt_id` | `Asking`. The corresponding `settled` event returns the agent to `Working`. |
| `message.complete` with `outcome: "completed"` | `Stopped(Finished, payload.text)`. |
| `outcome: "cancelled"` and `status: "interrupted"` | `Stopped(Esc, None)`. A failed turn returns `Stopped(Error(outcome), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged gateway reply (measured).

```json
{"jsonrpc":"2.0","id":7,"result":{"admission_id":"46fd6f19886c4e469ea1ce8c51b1c7fd","ref":{"profile_id":"...","session_id":"sample-session"},
    "sequence":1,"status":"queued","outcome":null,"authority_epoch":1,"execution_generation":null}}
```

## Message delivery

Send even while busy, with a fresh `input_id` as required by the API. Check `result.admission_id`. The gateway queues messages itself.

```json
{"jsonrpc":"2.0","id":7,"method":"prompt.submit","params":{"session_id":"<id>","input_id":"<uuid>","queued":true,"text":"[tauminus from 19a627af]\nCheck A."}}
```

## Behaviour

The gateway shell lacks the Tauminus environment (measured). Ctrl+C can cause a queued message to run immediately. The gateway may keep working after the client closes.

## Tests and open questions

Try the full sequence of attaching, creating a session and opening the TUI. Send with a draft present, close the client while busy and check the gateway. Try two `--oneshot` turns with the same id.

| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Copilot CLI 1.0.129, Windows 11, mock model (measured) | Yes | Yes (documented) | Yes | `session.send` with `enqueue`. |

## TUI launch

Run `copilot --ui-server --port <port> --session-id <uuid>`. Set `COPILOT_AUTO_UPDATE=false`. Append `<dir>/intro` to `COPILOT_CUSTOM_INSTRUCTIONS_DIRS` using a comma. Write the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md) unchanged to `intro/AGENTS.md`. Connect over loopback and send each JSON-RPC message with the header `Content-Length: <UTF-8 byte count>\r\n\r\n`. Replace the placeholder with the UTF-8 byte count. Use `sessionId` from the first reply.

```
{"jsonrpc":"2.0","id":1,"method":"session.getForeground","params":{}}
{"jsonrpc":"2.0","id":2,"method":"session.resume","params":{"sessionId":"<uuid>","disableResume":true,"requestPermission":false}}
```

## Headless launch

`copilot --help` gives `copilot --session-id <uuid> -p "<task>" --silent` followed by `copilot --resume=<uuid> -p "<text>" --silent` (documented). Stdout contains only the agent's answer.

## Events

| CLI event and field | App event |
| --- | --- |
| `session.resume` succeeds for `sessionId` | `Started(sessionId)`. |
| `user.message.data.content` or `permission.completed` with approval | `Working`. |
| `permission.requested`, `user_input.requested`, `elicitation.requested` or `exit_plan_mode.requested` | `Asking`. |
| `session.idle` without `aborted: true` | `Stopped(Finished, answer)`. Take the last `assistant.message.data.content` with empty `toolRequests` after the new prompt. |
| `abort.reason` or `session.error.data.message` | `Stopped(Esc, None)` or `Stopped(Error(message), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged `assistant.message` payload (measured).

```json
{"originatingMessageId":"00000000-0000-4000-8000-000000000012","content":"ANSWER to <...>","toolRequests":[]}
```

## Message delivery

Check `session.getForeground` again. Report an error if the session has changed. Use the RPC below for the first task too. Check `result.messageId`.

```json
{"jsonrpc":"2.0","id":3,"method":"session.send","params":{"sessionId":"<uuid>","prompt":"[tauminus from 19a627af]\nCheck A.","agentAuthored":true,"mode":"enqueue"}}
```

## Behaviour

The loopback port does not authenticate requests even when a token is set (measured). Another user's process on the same machine can send commands. Esc may clear the queue.

## Tests and open questions

Send with a draft present and the approval dialog open. Press Esc and check for just one stop even if `session.idle` arrives. Try a headless resume by UUID.

| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Grok Build 1.0.116 and 2.0.25, Windows 11, mock model (measured) | Yes | Yes (documented) | Yes | ACP through the leader or an initial argument followed by `Stop`. |

## TUI launch

Follow the CLI's actual launch path. For the leader path (measured on 1.0.116), run these three commands in order with the shared environment. The stdio client uses JSON-RPC with one object per line. Wait for `initialize`, then open the TUI and load the right session.

```
grok --leader-socket <run_folder>/grok.sock agent leader --no-exit-on-disconnect --relay-on-demand --no-auto-update
grok agent --leader --leader-socket <run_folder>/grok.sock stdio
grok --leader --leader-socket <run_folder>/grok.sock --session-id <uuid> --rules "<intro>"
```

For the hook path (measured on 2.0.25), run `grok --session-id <uuid> --rules "<intro>" "<task>"`. Install `~/.grok/hooks/tauminus.json` using the Windows or Unix template below. Repeat the `Stop` entry for `SessionStart`, `UserPromptSubmit`, `Notification`, `StopFailure` and `StopCancelled`. Change both the key and the event name in the command.

```json
{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"powershell.exe","timeout":10,
  "args":["-NoProfile","-Command","if (Test-Path Env:TAUMINUS_HELPER) { if (Test-Path -LiteralPath (Get-Content Env:TAUMINUS_HELPER)) { & (Get-Content Env:TAUMINUS_HELPER) hook grok Stop } }; exit 0"]}]}]}}
```

```json
{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"/bin/sh","timeout":10,
  "args":["-c","if [ -x \"$TAUMINUS_HELPER\" ]; then \"$TAUMINUS_HELPER\" hook grok Stop; fi; exit 0"]}]}]}}
```

## Headless launch

For both versions, `grok --help` lists `grok --session-id <uuid> -p "<task>"` followed by `grok --resume <uuid> -p "<text>"` (documented). Read plain stdout or `lastAssistantMessage` when a hook is available.

## Events

| CLI event and field | App event |
| --- | --- |
| Successful `session/load` or `SessionStart.sessionId` | `Started(sessionId)`. |
| A new `_x.ai/queue/changed.runningPromptId` or `UserPromptSubmit.prompt` | `Working`. |
| `session/request_permission` or `Notification.notificationType` set to `permission_prompt` | `Asking`. |
| `_x.ai/session/prompt_complete.stopReason` is `end_turn`, or `Stop` fires | `Stopped(Finished, answer)`. Join the text from `session/update` events of type `agent_message_chunk` or take `lastAssistantMessage`. |
| `cancelled` or `StopCancelled` | `Stopped(Esc, None)`. |
| `StopFailure.error` or an abnormal ACP exit | `Stopped(Error(detail), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged CLI payload (measured).

```json
{"hookEventName":"stop","sessionId":"11111111-2222-4333-8444-777777777702",
 "transcriptPath":"...\\agent-transcripts\\<id>\\<id>.jsonl","promptId":"00000000-0000-4000-8000-000000000013",
 "permissionMode":"auto","reason":"end_turn","stopHookActive":true,
 "lastAssistantMessage":"ANSWER to <...>","backgroundTasks":[],"sessionCrons":[]}
```

## Message delivery

With a leader, send the first two lines on connection, then use `session/prompt` for each message. The prompt reply arrives only when the turn ends.

```
{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":1,"clientCapabilities":{}}}
{"jsonrpc":"2.0","id":2,"method":"session/load","params":{"sessionId":"<uuid>","cwd":"...","mcpServers":[]}}
{"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{"sessionId":"<uuid>",
    "prompt":[{"type":"text","text":"[tauminus from 19a627af]\n..."}]}}
```

With hooks, `deliver` returns `Hold`. At `Stop`, join all held messages in order with LF, keep each marker and print one object on stdout. An idle agent must wait for another turn. If there are no messages, write no bytes.

```json
{"decision": "block", "reason": "[tauminus from 19a627af]\nCheck A.\n[tauminus from 78ef105c]\nCheck B."}
```

## Behaviour

The help for 1.0.116 omits `--leader` (measured). An untrusted folder holds the first prompt until the user responds.

## Tests and open questions

Check whether New agent actually starts the leader or uses hooks. Try sending two messages with a draft present on both paths. Run `-p` twice in the same conversation.

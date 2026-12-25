| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Gemini CLI 0.74.1, Windows 11, ConPTY, mock API (measured) | Yes | Yes (documented) | Yes | `--prompt-interactive` followed by `AfterAgent`. |

## TUI launch

Run `gemini --session-id <uuid> --prompt-interactive "<task>"`. Install the extension once with `gemini extensions install <dir>/gemini-ext --consent`. The user confirms trust. In `gemini-ext`, write `gemini-extension.json` containing `{"name":"tauminus","version":"1.0.0"}`. Write `hooks/hooks.json` using the template below with four keys at the same level. Substitute `SessionStart`, `BeforeAgent`, `AfterAgent` and `Notification` for `E`.

```json
{"hooks":{"<E>":[{"hooks":[{"type":"command","name":"tauminus","command":"<command>","timeout":10000}]}]}}
```

Replace `<command>` with the Windows or Unix line below after substituting the event name and escaping it for JSON. `SessionStart` prints `{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"<intro>"}}` with the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md).

```
if ($env:TAUMINUS_HELPER -and (Test-Path -LiteralPath $env:TAUMINUS_HELPER)) { & $env:TAUMINUS_HELPER hook gemini <E> }; exit 0
if [ -x "$TAUMINUS_HELPER" ]; then "$TAUMINUS_HELPER" hook gemini <E>; fi; exit 0
```

## Headless launch

`gemini --help` gives `gemini --session-id <uuid> -p "<task>" --output-format text` (measured). Follow up with `gemini --resume <uuid> -p "<text>" --output-format text`. Read `prompt_response` if present, otherwise use stdout. Resume by UUID was tested in the TUI.

## Events

| CLI event and field | App event |
| --- | --- |
| `SessionStart.session_id` | `Started(session_id)`. |
| `BeforeAgent.prompt` | `Working`. |
| `Notification.notification_type` is `ToolPermission` | `Asking`. |
| `AfterAgent.prompt_response` | `Stopped(Finished, answer)`. When `stop_hook_active` is true, strip the previously seen cumulative prefix and its LF if they match. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

These are two consecutive abridged payloads (measured).

```
{"prompt":"slow task two","prompt_response":"A","stop_hook_active":false}
{"prompt":"slow task two","prompt_response":"A\nB","stop_hook_active":true}
```

## Message delivery

`deliver` returns `Hold`. At `AfterAgent`, join all held messages in order with LF, keep each marker and print one object on stdout. An idle agent must wait for another turn. If there are no messages, write no bytes.

```json
{"decision": "deny", "reason": "[tauminus from 19a627af]\nCheck A.\n[tauminus from 78ef105c]\nCheck B."}
```

## Behaviour

Gemini puts `reason` in the next user prompt and may show an error in the TUI (measured). Esc skips `AfterAgent`.

## Tests and open questions

Send two messages with a draft present. Check `BeforeAgent.prompt` and the answer after three consecutive follow-ups. Try Esc and launch outside the app to check that the hook stays silent.

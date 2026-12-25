| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Codex CLI 0.179.0, Windows 11, mock model (measured) | Yes | Yes | Yes | The first task goes through an argument, then `thread/queue/add`. |

## TUI launch

Run `codex <flags> "<task>"`. Add no files. For each `E` in `SessionStart`, `UserPromptSubmit`, `Stop` and `Interrupt`, add the first argument pair below. Add the last pair only once, after obtaining the hashes. On Unix omit `& `. Escape the path for both the shell and TOML.

```
-c
hooks.<E>=[{hooks=[{type="command",command="& \"<helper>\" hook codex <E>",timeout=5}]}]
-c
hooks.state={'<key>'={trusted_hash="<currentHash>"}}
```

Run `codex app-server` with the four hook pairs above, the same working directory and the same `CODEX_HOME`. After the handshake below, call `hooks/list` with `{"cwds":["<cwd>"]}`. Take `key` and `currentHash` from each newly added hook with `source: "sessionFlags"` in the correct working directory. Combine the four keys in one `hooks.state` table. Report an error if a hash is missing. `SessionStart` prints `{"hookSpecificOutput":{"hookEventName":"SessionStart","additionalContext":"<intro>"}}` with the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md).

## Headless launch

`codex exec resume --help` and [`adapters.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/adapters.md) give the syntax `codex exec "<task>"` followed by `codex exec resume <id> "<text>"` (measured). Omit `--json` to keep the output tab readable, since the hooks already give the id and answer. Keep the `-c` pairs after the subcommand. The two turns in [`adapters.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/adapters.md) had the same `SessionStart.session_id` and a readable `Stop.last_assistant_message`.

## Events

| CLI event and field | App event |
| --- | --- |
| `SessionStart.session_id` | `Started(session_id)`. When `source` is `compact`, return only the intro. |
| `UserPromptSubmit.prompt` | `Working`. |
| OSC 7501 `working`, `blocked` | The agent starts working or asks for input, respectively. |
| `Stop.last_assistant_message` | `Stopped(Finished, last_assistant_message)`. |
| `Interrupt` | `Stopped(Esc, None)`. |
| A new `event_msg` line in `transcript_path` with `payload.type: "task_complete"` and `payload.error.message` | `Stopped(Error(message), None)`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This is an abridged payload (measured).

```json
{"session_id":"00000000-0000-4000-8000-000000000002","transcript_path":"R1","cwd":"C:\\shop",
 "hook_event_name":"SessionStart","model":"mock-model","permission_mode":"default","source":"startup"}
```

## Message delivery

Connect to `codex app-server` in the same home directory. Write JSONL and wait for the `initialize` reply before sending `initialized`. Use a fresh UUID for `clientUserMessageId` and check `result.queuedSubmission.id`.

```
{"id":1,"method":"initialize","params":{"clientInfo":{"name":"tauminus","title":null,"version":"0.0.0"},"capabilities":{"experimentalApi":true}}}
{"method":"initialized"}
{"id":2,"method":"thread/queue/add","params":{"threadId":"00000000-0000-4000-8000-000000000001","clientUserMessageId":"00000000-0000-4000-8000-000000000011","input":[{"type":"text","text":"[tauminus from 19a627af]\nAlso check the tests."}]}}
```

## Behaviour

`SessionStart` arrives only with the first prompt. The sandbox may ask the user to let the shell connect.

## Tests and open questions

Change the working directory and check the hashes. Send with a draft present and while the agent is asking for input. Run `tauminus ls` directly in the sandbox on each OS, especially macOS and Linux.

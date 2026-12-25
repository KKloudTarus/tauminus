| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Goose 1.64.0, Windows 11, mock model (measured) | No | Yes (documented) | Yes | The default TUI has no input channel for messages. |

## TUI launch

The user runs `goose session --name <name> --system "<intro>"`. Use the intro from [`agent-text.md`](https://github.com/KKloudTarus/tauminus/blob/assets/agent-calls-epic/design/agent-text.md) and the shared environment. Install no files in the project.

## Headless launch

`goose run --help` gives the syntax `goose run --name <name> --quiet -t "<task>"` followed by `goose run --resume --name <name> --quiet -t "<text>"` (measured). Use a name unique to the session and read stdout.

## Events

| CLI event and field | App event |
| --- | --- |
| There are no default session or prompt hooks. | Hooks emit neither `Started` nor `Working`. |
| `GOOSE_STATUS_HOOK` reports only `waiting`. | This is insufficient to emit `Asking`. |
| `Stop.last_assistant_message` appeared only in the test plugin. | The default TUI does not yet emit `Stopped`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

This payload comes from the plugin in the test project (measured).

```json
{"event":"Stop","session_id":"sample_session","matcher_context":null,"last_assistant_message":"...","working_dir":"C:\\shop"}
```

## Message delivery

The TUI returns `cannot_receive`. In headless mode `-t` takes the whole message as one argument.

## Behaviour

When the plugin returns `decision: "block"`, Goose treats `reason` as the policy's reason for refusing to end the turn (measured).

## Tests and open questions

Run two `run` turns with the same name. Ask the agent to recall a word and check stdout with `--quiet`. Check `tauminus ls` from the shell in the TUI.

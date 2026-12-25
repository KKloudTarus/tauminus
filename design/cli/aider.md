| Version and system | TUI worker | Headless worker | Calls `tauminus` | TUI input |
| --- | --- | --- | --- | --- |
| Aider 0.86.2, Python venv, Windows 11, mock model (measured) | No | Yes (documented) | No | There is no input channel for messages (from code). |

## TUI launch

The user runs `aider`. Add no arguments, files or intro. On Windows unset `TERM` if the value from Git Bash prevents prompt_toolkit from opening the console (measured).

## Headless launch

`aider --help` describes `aider --message "<task>"` (measured). Take the run's output when the process exits. `--restore-chat-history` reads history shared by folder. There is no separate id to resume the right worker, so `send` returns `cannot_receive`.

## Events

| CLI event and field | App event |
| --- | --- |
| There are no hooks for opening a session or starting a turn. | The TUI emits neither `Started` nor `Working`. |
| `--notifications-command` has no payload. | It cannot distinguish `Asking` from `Stopped`. |
| The TUI PTY exits with `code` | `Ended(Exited(code))`. |

Aider calls the same notification command while waiting for input (measured).

## Message delivery

The TUI returns `cannot_receive`. Headless mode takes the first task as one argument to `--message`.

## Behaviour

Aider has neither a shell tool to call the helper itself nor a TUI input channel for messages (from code). Two sessions in the same folder share `.aider.chat.history.md`.

## Tests and open questions

Run `--message` once for a one-word answer and once for a file edit. Check whether stdout also contains a diff and commit notices. Try a follow-up to check the error.

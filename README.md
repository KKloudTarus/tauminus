# Files for the EPIC "Agent calls across CLIs"

This branch only holds files that the issues link to. It is never merged.

| Path | What it is |
|---|---|
| `mock/index.html` | The app's own interface with sample data and the planned changes. One file. Download it and open it in a browser. |
| `mock/data.mjs` | The sample data behind the mock. |
| `mock/mock.diff` | How the mock changes the interface code. It is mock quality, not code to merge. It applies to commit `b0b173fd` of #1161, not to `main`. |
| `screens/` | Screenshots of the mock, dark and light. |
| `design/protocol.md` | The `tauminus` command: requests, replies, printed text and errors. |
| `design/model.md` | States, events, limits, storage and when the opener is told. |
| `design/agent-text.md` | The introduction and guide that agents read, and the prompts used to try them. |
| `design/ui.md` | Settings, the check window, the Agents list, worker windows and closing. |
| `design/adapters.md` | The adapter contract and what each CLI can do. |
| `design/cli/` | One file per CLI with its exact commands, hooks and channels. |

Line numbers in `design/` refer to commit `c0054f7f`.

Files named `cross-host` belong to the sub-issue about calls between this computer and a host. Open `mock/cross-host.html` locally.

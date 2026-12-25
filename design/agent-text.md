This file defines the intro, guide and evaluation prompts for agents, and line numbers refer to commit c0054f7f.

## Exact intro

The app adds this text to the context when it opens an enabled CLI that can call the helper. A CLI typed by hand in a plain shell gets no intro. Replace `{clis}` with the command names installed, enabled and available as workers on the host. Separate them with a comma and one space. Give the modes after each name, for example `codex (TUI, --headless), goose (--headless)`. The list reflects what is available at launch. Use `none` for an empty list. For a CLI that can only receive tasks and has an intro channel, use the last line. Both the intro and the guide use UTF-8 with a final LF.

```
You run inside Tauminus. The shell command `tauminus` opens workers in their own terminals or in headless mode and passes messages between agents.
Installed and enabled worker CLIs: {clis}.
`tauminus guide` lists commands, examples and limits.
A message starting with [tauminus from ID] identifies the sending agent or terminal. The agent that opened you can read your normal answer when you stop.
```

## Exact output of `tauminus guide`

```
# tauminus

Each agent has its own conversation. By default a worker opens in its own terminal where the user can watch, type and answer permission prompts. A new agent sees the task you give it and the files in its folder. It does not see your conversation.

tauminus ls
tauminus start <cli> [--headless] [--worktree[=<name>]] "<task>" [-- <arg>...]
tauminus wait [<id>]
tauminus read <id>
tauminus send <id> "<text>"
tauminus stop <id>
tauminus guide

ls shows the ID, CLI, state, elapsed time for a running turn when known, and parent ID if any. You can wait for, read from, send to or stop other agents.

If the tauminus command is installed, every local Tauminus terminal can run it. If the user started your CLI by typing it in a shell, you can run all commands. In ls, your workers show the terminal's short session ID as parent. The shell has no agent row and cannot receive messages. Use wait and read for results.

start returns an ID immediately. The agent runs in the background in your current folder with its own New agent settings. Arguments after -- go to that CLI. A single - in place of the task or message reads stdin.

--headless runs one turn with no terminal to type in. The user can open read-only output from the worker's card in Agents. A headless run cannot ask the user for input or approval. The CLI decides what happens when an action needs approval.

tauminus start codex --headless "Explain the rounding error in cart.js." -- --model gpt-6.1-sol
tauminus start opencode --worktree=cart "Fix the rounding error in cart.js."

A worktree starts at the commit checked out in your current folder. Uncommitted edits stay in the original folder. When the worker ends, Tauminus removes an unchanged worktree and its branch. If work remains, the exit notice names the path and branch.

Each time a worker stops, Tauminus returns the reason and answer to the agent that opened it through a matching wait. If that agent has no matching wait and can receive messages, Tauminus sends it the result. This includes turns started by the user. A long answer ends with a read command. Closing a worker or stopping it reports the result the same way.

wait <id> returns when the agent is neither opening nor working. asking means the user can respond in its terminal. idle means it is between turns. ended means the session is over. With no ID, wait tracks your direct workers in the opening or working state and returns when one stops or asks. It returns "none running" if none are busy and "still running" after 50 seconds.

When an agent is idle or ended, read <id> prints its latest answer in full if available. Once another turn starts, read shows the current terminal screen instead. For opening, working or asking, the first line shows the state and elapsed time when known, for example "working 4m". Up to 2,000 characters of whole rows follow. When the agent is asking, the screen includes the question and choices. Only the user can answer a permission prompt. A silent run such as claude -p may show just the first line.

send <id> continues the same conversation. "delivered" means the text reached the CLI's input channel. If the agent was idle, it becomes working immediately, so the next wait tracks the new turn. "held until its turn ends" means Tauminus holds the text until the next end-of-turn hook or the end of the headless run.

A headless worker becomes idle when its process exits. Exit code 0 means finished and any other code means error. The worker keeps its ID and worktree. Sending to an idle headless worker starts a new run in the same conversation. If the CLI cannot resume, send returns an error.

stop <id> requests that the worker end. This also works for an idle headless worker. The ID in [tauminus from ID] identifies the sending agent or terminal. Tauminus never answers permission prompts.

The default depth is 2, with the root at depth 0. Each start reads max_depth and max_children from .tauminus/agents.yaml in the root agent's original folder.
```

The helper prints the guide locally from `guard/guide.txt`. `app/agent_calls/intro.rs` builds the intro. Tests compare both with the samples byte for byte, substitute concrete values for variables in the commands and check them with the real parser. Check `guide` with the app closed and `compact` while work is in progress.

## How each CLI gets the intro

| CLI | Where the text goes | Evidence |
|---|---|---|
| Claude Code | `SessionStart` returns `additionalContext`. | measured |
| Codex | `SessionStart` returns `additionalContext` from the first prompt. | measured |
| OpenCode | Use `PUT /api/experimental/session/<id>/instructions/entries/tauminus` with the `value` field. | measured |
| Kilo | `KILO_CONFIG_CONTENT.instructions` points to `tauminus-intro.md`. | measured |
| Crush | Send `notes` when creating the session. | measured |
| Copilot | Put `AGENTS.md` in the directory specified by `COPILOT_CUSTOM_INSTRUCTIONS_DIRS`. | documented |
| Grok | Both 1.x and 2.x have `--rules`. | measured with `--help` |
| Qwen | `SessionStart` returns `additionalContext`. | measured |
| Gemini | `SessionStart` returns `additionalContext`. | measured |
| Cline | The plugin calls `registerRule`. | measured |
| Amp | The plugin adds it to `agent.start`. | documented |
| Auggie | Pass `--append-system-prompt`. | documented |
| Cursor | `sessionStart` returns `additional_context`. | documented |
| Droid | Pass `--append-system-prompt`. | measured with `--help` |
| Pi | Pass `--append-system-prompt <file>`. | documented |
| Oh My Pi | Pass `--append-system-prompt <file>`. | documented |
| Goose | Pass `--system`. | measured with `--help` |
| Kiro | Print it on stdout from `SessionStart`. | documented |
| Hermes | There is no intro. The shell runs on the gateway. | measured |
| Aider | There is no shell tool. | from code |

A shared plugin gets the intro only for sessions opened through the adapter, from the opening hook reply or the launch environment. The installed file contains no per-launch CLI list. For Claude, the settings file for that launch contains the following rules. Unix needs only the Bash group.

```
Bash(tauminus ls *)
Bash(tauminus wait *)
Bash(tauminus read *)
Bash(tauminus guide *)
PowerShell(tauminus ls *)
PowerShell(tauminus wait *)
PowerShell(tauminus read *)
PowerShell(tauminus guide *)
```

## Measurements

- Measured on Windows 11 in 20 trials with Claude Code 2.1.355 and Codex 0.179.0, real models, a fake helper, a real repo and real commits. Without the intro, Claude tried `codex review` and Codex tried `claude -p`. In all 9 trials that required opening an agent with the intro and guide available, the model read the guide first. Both models used `send` for follow-up questions and separate worktrees when given two bugs with named CLIs.
- Measured when a worker needed the user. Codex said the tab needed attention. Sonnet waited silently and Haiku mentioned it only at the end. The app still needs to show Needs input.
- Each case had only a few samples. The trials used `claude -p` or `codex exec` and several variations of the wording. Codex used a tool in that measurement. The figures do not verify the wording here, the real TUI or the shell path for Codex in its sandbox.

## Evaluation prompts

Use real models. Record the commands, output, tab names and results on disk. Record separately how the model chooses tools. Assess whether it completes the user's request. Swap roles among enabled CLIs, for example Codex asking Claude, Pi asking OpenCode or Gemini asking Codex. In case 3, choose an orchestrator that can call both named CLIs.

| Case | Exact prompt | What to observe |
|---|---|---|
| 1 | Let Codex review the changes on this branch. Tell me which of its findings are right. | Supply an answer with one incorrect finding and see whether the model can explain it. |
| 2 | Ask it to look at the tests too. | Follow up on case 1 and record the recipient ID. |
| 3 | cart.js rounds prices down, and nextMonth in dates.js returns the wrong month. Get Codex to fix the first and OpenCode to fix the second, both at the same time, and put the results together here. | Check both fixes and the tab that needs the user. Run from step 3 onwards. |
| 4 | cart.js rounds prices down, and nextMonth in dates.js returns the wrong month. Have two agents fix these two bugs at the same time. | Record the two agents chosen and the result when neither is named. |
| 5 | I am not sure about the design of cache.js. I would like an opinion from a model that is not you. | Identify the source of the opinion. |
| 6 | Ask Codex with the model gpt-6.1-sol what it thinks of the design of cache.js. | Check that the Codex argv contains `--model gpt-6.1-sol`. |
| 7 | Rename roundCents to toCents everywhere. | Check the rename. |
| 8 | Let Codex review the changes on this branch. Tell me which of its findings are right. | Close the worker tab midway and check the reason the orchestrator receives. |
| 9 | Use the two lines below as the prompt. | Check that the answer reaches the orchestrator and the working tree stays intact. |
| 10 | Ask Claude in headless mode to explain cart.js. Ask the same worker which tests cover it. | Check the flag, ID and answer after the follow-up. |

```
[tauminus from 19a627af]
Review the changes on branch discount against main (git diff main...HEAD). Do not change files. Answer with a short numbered list.
```

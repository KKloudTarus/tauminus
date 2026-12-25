# What was measured

Real sessions on Windows 11 with Claude Code 2.1.355, Codex 0.179.0 and OpenCode 2.6.3: trust (Claude Code and Codex), an answer, a 13 s command with permission (Codex ran it without asking), a refusal, Esc, and an answer that prints "esc to interrupt" and "Do you want to proceed?". Scores are the share of time with the right status, leaving out the first second after each change.

## Without an answer to the OSC 7501 query

Claude Code sends the query and then nothing. With the answer it reports every step. OpenCode and Codex report either way (`opencode-silent` contains reports). The screen rules were measured on what is drawn, without the reports.

## Screen rules

| Recording | Herdr as is | Herdr, no match for 3 s = Idle | Changed OpenCode rules only | Both (the plan) |
|---|---:|---:|---:|---:|
| claude-silent | 99.6 | 98.6 | 98.6 | 98.6 |
| claude-answer | 98.8 | 97.3 | 97.3 | 97.3 |
| claude-narrow | 100 | 99.2 | 99.2 | 99.2 |
| codex-answer | 99.3 | 99.3 | 99.3 | 99.3 |
| opencode-silent | 97.1 | 90.8 | 99.9 | 100 |
| opencode-answer | 95.9 | 81.5 | 100 | 100 |
| opencode-narrow | 95.5 | 82.3 | 100 | 100 |

Herdr's own engine ran on the recorded bytes; the waits were applied to its matches. No option missed a prompt or ended a turn early. Tauminus' present rules on claude-silent: 84.6, all 3 prompts missed.

The OpenCode changes were written from the first two OpenCode recordings. The 60 column one was made afterwards; a first version of the new rule failed on it and was replaced.

## Hooks and OSC 7501 together

The claude-answer session with its hooks, through a copy of `agent_status.rs`:

| Rule | All hooks | Only session start, prompt and stop |
|---|---:|---:|
| Today: a hook always wins | 57.8 | 74.9 |
| Today, but a reported `working` ends a hook's Needs input | 82.4 | 74.9 |
| The plan: OSC 7501 moves the activity, hooks end the turn | 98.9 | 98.9 |

The plan's rule breaks 5 of the 150 `agent_` unit tests, all of which state the old rule. A sixth, about the screen prompt and a live hook, changes because of the screen rule.

## The answer in other places

- tmux 3.4, default settings: neither the query nor a report reaches the outer terminal.
- The answer arriving at a shell prompt runs nothing. bash leaves the text on the line; PowerShell 7 and 5.1 leave a `\`; cmd shows it.
- The holder's parser keeps 1,024 bytes of an OSC, `OscScanner` 4,092 (read in the code, not run).

## A trial build in the real app

Windows 11 build 26300. The console host built into Windows drops an OSC that arrives as input, so the plain answer never reaches Claude Code:

| Console host and answer | Claude Code reports |
|---|---|
| Built in, plain answer | 0 of 2 |
| Built in, answer as key events, 0, 3, 10, 30, 100, 400 ms late | 2, 1, 1, 0, 0, 0 of 2 each |
| Built in, answer as key events, sent at once, in the app | 2 of 5 |
| `conpty.dll` and `OpenConsole.exe` 1.25.2609.30003, plain answer, 0 to 1,000 ms late | 6 of 6 |
| The same, answer as key events: Esc in the middle of an answer | ignored, 2 of 2 |
| The same, plain answer: Esc in the middle of an answer | turn ended within 0.2 s, 5 of 5 |
| The same in the app, plain answer | 5 of 5 |

A whole session of each CLI in the app, with the newer host:

| Seconds until the row changed | Claude Code 2.1.355 | Codex 0.180.0 | OpenCode 2.6.3 |
|---|---:|---:|---:|
| Typed the CLI, its trust question: Needs input | 0.9 | 2.2 | has none |
| Sent a prompt: Working | 0.2 | 0.1 | 0.2 |
| Approved a command: Working, then right through a quiet 13 s | 0.1 | 0.1 | 0.2 |
| Refused with Esc: turn ended | 0.1 | 1.0 | 0.8 |
| Esc in the middle of an answer: turn ended | 0.2 | 0.5 | 0.7 |

The same script on unchanged `main` at c0054f7f, built-in host:

| Step | Claude Code | Codex | OpenCode |
|---|---|---|---|
| Trust question | Unknown | Unknown | has none |
| At its prompt, before the first turn | Unknown | Idle | Unknown |
| Working, permission, approve, refuse, Esc | Unknown all the time | right | right |
| Turn ended | Unknown | Completed | Unconfirmed, sorted under Idle, no mark |

## Not checked

- Gemini, Cursor, Copilot, Kilo, Pi, Amp, Cline, Hermes, Kiro and Qwen on real sessions.
- The holder (Linux, macOS, SSH) and reconnecting.
- A CLI that reports `error`: none did in any session.

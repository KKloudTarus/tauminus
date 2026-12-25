// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later
// OSC 7501 records as real CLIs sent them on Windows after a terminal answered the query,
// in order, with seconds from the start. Texts (msg, title) and session ids are removed;
// `want` is the word the Agents list must show when the pane is not in view.
export const RECORDINGS = [
  { cli: "Claude Code 2.1.355", logo: "claude", steps: [
    { at: 1.5, r: { state: "blocked", kind: "permission" }, note: "Asks to trust the folder", want: "Needs input" },
    { at: 7.5, r: { state: "clear" }, note: "Trust answered", want: "Unknown" },
    { at: 9.1, r: { state: "idle" }, note: "Ready. No turn has run, so this is not Done", want: "Idle" },
    { at: 26.3, r: { state: "working" }, note: "Prompt sent", want: "Working" },
    { at: 31.4, r: { state: "blocked", kind: "permission" }, note: "Asks to run a command", want: "Needs input" },
    { at: 36.3, r: { state: "working" }, note: "Allowed", want: "Working" },
    { at: 56.4, r: { state: "done" }, note: "Turn ended", want: "Done" },
    { at: 61.0, r: { state: "working" }, note: "Next prompt", want: "Working" },
    { at: 63.5, r: { state: "blocked", kind: "permission" }, note: "Asks to write a file", want: "Needs input" },
    { at: 67.7, r: { state: "idle" }, note: "Refused: the CLI says idle, not done", want: "Done" },
  ] },
  { cli: "Codex 0.179.0", logo: "codex", steps: [
    { at: 3.1, r: { state: "blocked", kind: "permission", id: "startup/trust" }, note: "Trust question, sent as a child", want: "Needs input" },
    { at: 7.1, r: { state: "clear", id: "startup/trust" }, note: "Trust answered", want: "Unknown" },
    { at: 10.3, r: { state: "working" }, note: "Prompt sent", want: "Working" },
    { at: 18.6, r: { state: "done" }, note: "Turn ended", want: "Done" },
    { at: 22.2, r: { state: "idle" }, note: "Idle after done keeps the result", want: "Done" },
    { at: 89.1, r: { state: "working" }, note: "Next prompt", want: "Working" },
    { at: 97.7, r: { state: "blocked", kind: "permission" }, note: "Asks to run a command", want: "Needs input" },
    { at: 101.9, r: { state: "working" }, note: "Allowed", want: "Working" },
    { at: 104.2, r: { state: "idle" }, note: "Turn ended without a result", want: "Done" },
  ] },
  { cli: "OpenCode 2.6.3", logo: "opencode", steps: [
    { at: 5.2, r: { state: "idle" }, note: "Ready", want: "Idle" },
    { at: 31.7, r: { state: "working" }, note: "Prompt sent, root record", want: "Working" },
    { at: 31.8, r: { state: "working", id: "ses_1" }, note: "The same turn again, as a child", want: "Working" },
    { at: 34.1, r: { state: "blocked", kind: "permission" }, note: "Asks to run a command", want: "Needs input" },
    { at: 34.1, r: { state: "blocked", kind: "permission", id: "ses_1" }, note: "The child waits too", want: "Needs input" },
    { at: 38.4, r: { state: "working" }, note: "Allowed; the child still counts as waiting", want: "Needs input" },
    { at: 38.4, r: { state: "working", id: "ses_1" }, note: "17 ms later the child works again", want: "Working" },
    { at: 55.4, r: { state: "clear", id: "ses_1" }, note: "Child closed. The run must not become Unknown", want: "Working" },
    { at: 55.4, r: { state: "idle" }, note: "Turn ended. OpenCode never says done", want: "Done" },
  ] },
];

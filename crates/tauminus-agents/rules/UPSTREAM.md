# Screen rules

The `*.toml` files here and `../src/manifest.rs` come from
[herdr](https://github.com/herdrdev/herdr) at commit
`fc0f99a5c54e40e60270c4f91c20ebaef03bb924`, under the Apache License 2.0
(`LICENSES/Apache-2.0.txt`). Herdr ships no `NOTICE` file.

## Rule files

From `src/detect/manifests/`, for the products in the Tauminus catalog: `amp`,
`claude`, `cline`, `codex`, `cursor`, `gemini`, `github-copilot`, `hermes`,
`kilo`, `kiro`, `opencode`, `pi` and `qwen`. That is 83 upstream rules. Each
file is copied as it is under a licence header, but for the changes below.

Left out, because the catalog has no such product: `antigravity`, `devin`,
`droid`, `grok`, `kimi`, `letta`, `maki`, `muse` and `qodercli`.

### Questions quoted in answers

An answer can repeat the question and even print "1. Yes 2. No". These
rules also look for the controls the user would use to answer it.

| File | Rules | What must be visible |
|---|---|---|
| Gemini, Qwen | `apply_or_allow_change`, `tool_confirmation` | A marked choice or a numbered choice in the dialog border |
| Amp, Cline | `approval_footer`, `tool_permission` | A marked choice or a key hint |
| Claude | `dynamic_workflow_prompt`, `bash_permission_prompt`, `generic_permission_prompt`, `legacy_no_prompt_blocker` | A selection, or the combined shortcuts left while the old dialog clears |
| Codex | `trust_directory`, `live_strong_blocker`, `weak_blocker` | A choice, key binding or footer |
| Hermes | `dangerous_command_approval`, `clarification_prompt`, `credential_prompt` | A selector, key hint or input prompt |
| Kiro | `question_panel` | Navigation arrows or a footer key |

### gemini.toml

Gemini CLI 0.74.1 asks whether to trust the folder before its first prompt.
The local `folder_trust` rule requires the selected choice and the bottom
border. The dialog follows the startup text or fills the screen. Short
panes show a Ctrl+O hint instead of the title. An answer quoting the dialog
above the composer or after prose does not match. The `trust_restart` rule
uses engine 4’s `starting` state until the restart message clears. This keeps
startup from generating a turn result. Local version `2027.01.01.1`.

### opencode.toml

| Change | Why | Recordings that need it |
|---|---|---|
| `interrupt_hint_working` reads the last two rows with text, not the whole screen, and also takes `esc interrupt` | An answer that printed "esc to interrupt" stayed Working | `opencode-silent`, `opencode-answer`, `opencode-narrow` |
| New rule `composer_idle`: the empty composer means Idle | Without it, Idle waits for the 3 s in which no rule matches | `opencode-silent`, `opencode-answer`, `opencode-narrow` |

### claude.toml

| Change | Why |
|---|---|
| `live_blocked_form` takes "enter to confirm" only with a choice on the screen, marked `❯` or numbered | An answer that quoted the footer read as a question |
| `bash_permission_prompt` and `generic_permission_prompt` have `kind = "permission"` | The row says what it waits for |
| New rules `folder-trust` and `repository-trust` | Upstream misses the trust questions of 2.1.345 and 2.1.346 in narrow panes and linked worktrees |
| New rules `prompt`, `compact-prompt` and `shortcuts-hint`: Idle | Upstream's `live_prompt_box` needs `❯`, which the console host built into Windows draws as `>`, and has no compact composer or shortcuts hint |

The new rules are ported from the rules Tauminus had. Their cases are in
`../tests/fixtures.rs`.

### codex.toml

| Change | Why |
|---|---|
| `osc_title_blocked`, and the same words under `osc_title_idle`'s `not`, take "Action Required" only after the `[ ! ]` or `[ . ]` Codex puts at the start of the title | A task summary in the title may hold the words |

## Engine

`../src/manifest.rs` is from `src/detect/manifest.rs`. The format, the regions,
the gates and the choice by priority are upstream's. The changes:

- Patterns run on `regex-automata` under a program size limit and a memory
  budget for each file, with nesting bounded.
- A file holds at most 64 rules (upstream 128).
- A refusal names the line it is about.
- `kind` (`permission`, `question` or `sign-in`) may be set on a `blocked`
  rule.
- A file with no rules loads: a user turns an agent's rules off with one.
- `version` is optional, at most four numbers of eight digits.
- The progress region gets `OSC 9 ; 4` reports only, not every `OSC 9`.
- No remote files, override folder or explanation output: Tauminus has its own
  rule book (`../src/rules.rs`), which also maps upstream's agent names
  (`claude`, `gemini`, `copilot`, `kiro`, `qwen`) to the catalog's.
- No rule match is not Idle at once. See ADR 0037 for the waits.

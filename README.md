# Agent status EPIC: files

Not merged into `main`. The issues link here.

- `mock/index.html`: download and open it. All statuses, light, dark, phone, and a replay of three real CLI sessions. The other files in `mock/` build and check it (`node mock/build.mjs`, `node mock/check.mjs`). It uses the app's sizes and colours but is not the app's code.
- `recordings/*.jsonl`: first line is the event list, then one `[seconds, output]` per line, as the CLI wrote it to a Windows terminal. Folder names, session ids and the plan name were replaced by text of the same length. `-silent`: the terminal did not answer the OSC 7501 query. `-answer`: it did. `-narrow`: 60 by 24 instead of 120 by 40.
- `recordings/truth.json`: size, and what the status is from which second on.
- `rules/opencode.toml`: from [Herdr](https://github.com/herdrdev/herdr) `fc0f99a5`, Apache-2.0, with two changes: `interrupt_hint_working` reads the last two lines, and `composer_idle` is new.
- `MEASUREMENTS.md`: what was run for each decision.
- `trial/trial.diff`: the throwaway code behind the measurements in the app, against `c0054f7f`. Not for merging: no tests, no holder, extra log lines, and a trust question still leaves a result.

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The text a CLI launched with calls on gets in its context, word for word
//! from the design's `agent-text.md`.

use crate::ports::WorkerCli;

/// The intro that lists `clis`, the workers that can be opened now.
#[must_use]
pub fn intro(clis: &[WorkerCli]) -> String {
    let workers: Vec<String> = clis
        .iter()
        .filter_map(|worker| {
            let modes = match (worker.tui, worker.headless) {
                (true, true) => "TUI, --headless",
                (true, false) => "TUI",
                (false, true) => "--headless",
                (false, false) => return None,
            };
            Some(format!("{} ({modes})", worker.cli.command()?))
        })
        .collect();
    let list = if workers.is_empty() {
        "none".to_owned()
    } else {
        workers.join(", ")
    };
    format!(
        "You run inside Tauminus. The shell command `tauminus` opens workers in their own \
         terminals or in headless mode and passes messages between agents.\n\
         Installed and enabled worker CLIs: {list}.\n\
         `tauminus guide` lists commands, examples and limits.\n\
         A message starting with [tauminus from ID] identifies the sending agent or terminal. \
         Only Tauminus starts a line with [tauminus: in the text it passes on, such a line starts \
         with \\[tauminus. \
         The agent that opened you can read your normal answer when you stop.\n"
    )
}

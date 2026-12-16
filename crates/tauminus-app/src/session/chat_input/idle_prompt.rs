// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The pane's screen, to see Claude Code at its idle, empty prompt: the
//! input box between two rules with only its prompt sign, a placeholder in
//! faint text or the cursor in it, as the last thing drawn, with the idle
//! footer's shortcuts hint under it and no turn footer offering to
//! interrupt. This mirrors the `prompt` and `shortcuts-hint` rules in
//! `crates/tauminus-agents/rules/claude-code.toml`.
use sha2::{Digest as _, Sha256};
use tauminus_domain::TerminalSize;

// Larger panes keep no model, so they never show the idle prompt here.
const CELL_LIMIT: usize = 200_000;
// The input box and its footer sit in the last rows drawn.
const ROWS: usize = 12;
// The footer under the box.
const FOOTER_ROWS: usize = 4;

pub(super) struct IdlePrompt {
    terminal: Option<avt::Terminal>,
    prefix: Vec<u8>,
    // The last rows as they were at the last start, Stop or input. Only rows
    // drawn differently since can show the CLI idle.
    before: Option<[u8; 32]>,
}

impl IdlePrompt {
    pub(super) fn new(size: TerminalSize) -> Self {
        let mut screen = Self {
            terminal: model(size),
            prefix: Vec::new(),
            before: None,
        };
        screen.reset();
        screen
    }

    pub(super) fn resize(&mut self, size: TerminalSize) {
        let (cols, rows) = (usize::from(size.cols()), usize::from(size.rows()));
        match &mut self.terminal {
            Some(terminal) if cols * rows <= CELL_LIMIT => terminal.resize(cols, rows),
            _ => self.terminal = model(size),
        }
        self.reset();
    }

    /// Something that may change the CLI's state happened: only output drawn
    /// after it can show the CLI idle.
    pub(super) fn reset(&mut self) {
        self.before = self
            .terminal
            .as_ref()
            .map(|terminal| digest(&tail(terminal)));
    }

    pub(super) fn output(&mut self, bytes: &[u8]) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        let joined;
        let mut rest = if self.prefix.is_empty() {
            bytes
        } else {
            joined = [std::mem::take(&mut self.prefix).as_slice(), bytes].concat();
            &joined
        };
        while !rest.is_empty() {
            match std::str::from_utf8(rest) {
                Ok(text) => {
                    terminal.feed(text);
                    return;
                }
                Err(error) => {
                    let (valid, remaining) = rest.split_at(error.valid_up_to());
                    terminal.feed(std::str::from_utf8(valid).unwrap_or_default());
                    let Some(length) = error.error_len() else {
                        // At most three bytes of an unfinished scalar.
                        self.prefix.extend_from_slice(remaining);
                        return;
                    };
                    terminal.feed("\u{fffd}");
                    rest = &remaining[length..];
                }
            }
        }
    }

    /// The CLI's turn footer offers to interrupt: a turn runs, whatever the
    /// reports say, as when another Stop hook keeps the turn going.
    pub(super) fn shows_busy(&self) -> bool {
        self.terminal.as_ref().is_some_and(|terminal| {
            tail(terminal)
                .iter()
                .any(|line| line.text().contains("esc to interrupt"))
        })
    }

    pub(super) fn shows_idle(&self) -> bool {
        self.empty_box().is_some_and(|footer| {
            footer
                .iter()
                .any(|line| line.text().contains("? for shortcuts"))
                && !footer
                    .iter()
                    .any(|line| line.text().contains("esc to interrupt"))
        })
    }

    /// The CLI's input box is empty, whether or not a turn runs.
    pub(super) fn shows_empty_box(&self) -> bool {
        self.empty_box().is_some()
    }

    // The footer under the input box, if the box is empty, the last thing
    // drawn, and drawn since the last start, Stop or input.
    fn empty_box(&self) -> Option<Vec<&avt::Line>> {
        let terminal = self.terminal.as_ref()?;
        let tail = tail(terminal);
        if self.before == Some(digest(&tail)) {
            return None;
        }
        let top = (0..tail.len().saturating_sub(2))
            .rev()
            .find(|&at| rule(tail[at]) && rule(tail[at + 2]))?;
        let footer = &tail[top + 3..];
        (empty_prompt(tail[top + 1])
            && footer.len() <= FOOTER_ROWS
            && !footer.iter().any(|line| rule(line)))
        .then(|| footer.to_vec())
    }
}

// The last rows drawn, above any blank rows.
fn tail(terminal: &avt::Terminal) -> Vec<&avt::Line> {
    let lines: Vec<_> = terminal.screen().visible_lines().collect();
    let end = lines
        .iter()
        .rposition(|line| !line.text().trim().is_empty())
        .map_or(0, |last| last + 1);
    lines[end.saturating_sub(ROWS)..end].to_vec()
}

fn digest(lines: &[&avt::Line]) -> [u8; 32] {
    let mut hasher = Sha256::new();
    for line in lines {
        hasher.update(line.text().as_bytes());
        hasher.update(b"\n");
    }
    hasher.finalize().into()
}

fn model(size: TerminalSize) -> Option<avt::Terminal> {
    let (cols, rows) = (usize::from(size.cols()), usize::from(size.rows()));
    (cols * rows <= CELL_LIMIT)
        .then(|| avt::Terminal::new(cols, rows).ok())
        .flatten()
}

fn rule(line: &avt::Line) -> bool {
    let text = line.text();
    let text = text.trim();
    text.chars().count() >= 20 && text.chars().all(|ch| ch == '─')
}

fn empty_prompt(line: &avt::Line) -> bool {
    let mut cells = line
        .cells()
        .iter()
        .filter(|cell| cell.width() > 0)
        .skip_while(|cell| cell.char() == ' ');
    cells
        .next()
        .is_some_and(|sign| matches!(sign.char(), '❯' | '>'))
        && cells.all(|cell| matches!(cell.char(), ' ' | '\u{a0}') || cell.pen().is_faint())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen(frame: &str) -> IdlePrompt {
        let mut screen = IdlePrompt::new(TerminalSize::new(60, 30).unwrap());
        screen.output(frame.as_bytes());
        screen
    }

    const RULE: &str = "────────────────────────────────────────";

    #[test]
    fn only_an_empty_idle_input_box_shows_the_cli_idle() {
        let idle = format!(
            "done\r\n{RULE}\r\n❯\u{a0}\x1b[2mTry \"fix lint\"\x1b[22m\r\n{RULE}\r\n  ⏸ manual mode on · ? for shortcuts"
        );
        assert!(screen(&idle).shows_idle());
        let typed = format!("{RULE}\r\n❯ fix lint\r\n{RULE}\r\n  ? for shortcuts");
        assert!(!screen(&typed).shows_idle());
        let working = format!("{RULE}\r\n❯ \r\n{RULE}\r\n  esc to interrupt");
        assert!(!screen(&working).shows_idle());
        assert!(screen(&working).shows_busy());
        assert!(!screen(&idle).shows_busy());
        // An empty box whose footer is not redrawn yet, or not the idle one.
        let half = format!("{RULE}\r\n❯\u{a0}\r\n{RULE}\r\n  ⏸ manual mode on");
        assert!(!screen(&half).shows_idle());
        assert!(screen(&working).shows_empty_box());
        assert!(screen(&half).shows_empty_box());
        assert!(!screen(&typed).shows_empty_box());
        // A box quoted above later output is not the CLI's input box.
        let quoted = format!("{RULE}\r\n> \r\n{RULE}\r\n? for shortcuts\r\n{RULE}\r\nmore");
        assert!(!screen(&quoted).shows_idle());
        // Output after a reset that leaves the rows as they were proves nothing.
        let mut unchanged = screen(&idle);
        unchanged.reset();
        unchanged.output(b"\x1b]0;title\x07\x1b[?25l");
        assert!(!unchanged.shows_idle());
        let mut reset = screen(&idle);
        reset.reset();
        assert!(!reset.shows_idle());
        // A scalar split between reads still draws the rule.
        let mut split = IdlePrompt::new(TerminalSize::new(60, 30).unwrap());
        let bytes = idle.as_bytes();
        for chunk in bytes.chunks(7) {
            split.output(chunk);
        }
        assert!(split.shows_idle());
    }
}

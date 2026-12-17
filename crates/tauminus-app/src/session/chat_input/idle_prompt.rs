// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The pane's screen, to see Claude Code at its idle, empty prompt: the
//! input box between two rules with only its prompt sign, a placeholder in
//! faint text or the cursor in it, as the last thing drawn, with the idle
//! footer's shortcuts hint under it and no turn footer offering to
//! interrupt. This mirrors the `prompt`, `working` and `shortcuts-hint` rules
//! in `crates/tauminus-agents/rules/claude-code.toml`.
//!
//! Only the box and its footer count, and only if the CLI wrote every one of
//! their rows since the last start, Stop or input: output elsewhere on the
//! screen, or rows that merely scrolled, prove nothing about the box.
use avt::parser::Function;
use avt::{Observation, Observer, Operation};
use std::ops::Range;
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
    // Each visible row, whether the CLI wrote it since the last start, Stop
    // or input.
    written: Vec<bool>,
}

impl IdlePrompt {
    pub(super) fn new(size: TerminalSize) -> Self {
        let mut screen = Self {
            terminal: model(size),
            prefix: Vec::new(),
            written: Vec::new(),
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

    /// Something that may change the CLI's state happened: only rows written
    /// after it can show the CLI idle.
    pub(super) fn reset(&mut self) {
        let rows = self
            .terminal
            .as_ref()
            .map_or(0, |terminal| terminal.size().1);
        self.written.clear();
        self.written.resize(rows, false);
    }

    pub(super) fn output(&mut self, bytes: &[u8]) {
        let Some(terminal) = &mut self.terminal else {
            return;
        };
        let mut written = Written {
            rows: &mut self.written,
            effect: Effect::Other,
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
                    terminal.feed_with(text, &mut written);
                    return;
                }
                Err(error) => {
                    let (valid, remaining) = rest.split_at(error.valid_up_to());
                    terminal
                        .feed_with(std::str::from_utf8(valid).unwrap_or_default(), &mut written);
                    let Some(length) = error.error_len() else {
                        // At most three bytes of an unfinished scalar.
                        self.prefix.extend_from_slice(remaining);
                        return;
                    };
                    terminal.feed_with("\u{fffd}", &mut written);
                    rest = &remaining[length..];
                }
            }
        }
    }

    /// The CLI's turn footer, right under its input box, offers to interrupt:
    /// a turn runs, whatever the reports say, as when another Stop hook keeps
    /// the turn going. Output above the box may quote the hint.
    pub(super) fn shows_busy(&self) -> bool {
        self.terminal.as_ref().is_some_and(|terminal| {
            let (_, tail) = tail(terminal);
            input_box(&tail).is_some_and(|(_, bottom)| interrupts(&tail[bottom + 1..]))
        })
    }

    pub(super) fn shows_idle(&self) -> bool {
        self.empty_box().is_some_and(|footer| {
            footer
                .iter()
                .any(|line| line.text().contains("? for shortcuts"))
                && !interrupts(&footer)
        })
    }

    /// The CLI's input box is empty, whether or not a turn runs.
    pub(super) fn shows_empty_box(&self) -> bool {
        self.empty_box().is_some()
    }

    // The footer under the input box, if the box is empty, the last thing
    // drawn, and the CLI wrote the box and the footer since the last start,
    // Stop or input.
    fn empty_box(&self) -> Option<Vec<&avt::Line>> {
        let terminal = self.terminal.as_ref()?;
        let (first, tail) = tail(terminal);
        let (top, bottom) = input_box(&tail)?;
        let written = (first + top..first + tail.len())
            .all(|row| self.written.get(row).copied().unwrap_or(false));
        (written && bottom == top + 2 && empty_prompt(tail[top + 1]))
            .then(|| tail[bottom + 1..].to_vec())
    }
}

// Which visible rows the CLI writes. A row it prints on or erases is written.
// Rows that scroll keep what they were, in their new places. Anything else
// that redraws rows, such as switching screens, leaves them unwritten.
struct Written<'a> {
    rows: &'a mut Vec<bool>,
    effect: Effect,
}

#[derive(Clone, Copy)]
enum Effect {
    // Printing may also scroll the region up one row, when it wraps.
    Write,
    ScrollUp(usize),
    ScrollDown(usize),
    Other,
}

impl Observer for Written<'_> {
    type Output = ();

    fn before(&mut self, _: &mut Observation<'_>, operation: &Operation) {
        self.effect = match operation {
            Operation::Function(
                Function::Print(_)
                | Function::Rep(_)
                | Function::El(_)
                | Function::Ech(_)
                | Function::Dch(_)
                | Function::Ich(_),
            ) => Effect::Write,
            Operation::Function(Function::Lf | Function::Nel) => Effect::ScrollUp(1),
            Operation::Function(Function::Su(count)) => {
                Effect::ScrollUp(usize::from(*count).max(1))
            }
            Operation::Function(Function::Ri) => Effect::ScrollDown(1),
            Operation::Function(Function::Sd(count)) => {
                Effect::ScrollDown(usize::from(*count).max(1))
            }
            _ => Effect::Other,
        };
    }

    fn resized(&mut self, _: usize, rows: usize) {
        self.rows.clear();
        self.rows.resize(rows, false);
    }

    fn dirty(&mut self, rows: Range<usize>) {
        let end = rows.end.min(self.rows.len());
        let rows = rows.start.min(end)..end;
        let region = &mut self.rows[rows];
        match self.effect {
            Effect::Write if region.len() == 1 => region.fill(true),
            Effect::Write => scroll_up(region, 1),
            Effect::ScrollUp(count) => scroll_up(region, count),
            Effect::ScrollDown(count) => {
                let count = count.min(region.len());
                region.rotate_right(count);
                region[..count].fill(false);
            }
            Effect::Other => region.fill(false),
        }
    }

    fn end(&mut self, _: &mut Observation<'_>) {}
}

fn scroll_up(region: &mut [bool], count: usize) {
    let count = count.min(region.len());
    region.rotate_left(count);
    let len = region.len();
    region[len - count..].fill(false);
}

// The last rows drawn, above any blank rows, and the first one's index.
fn tail(terminal: &avt::Terminal) -> (usize, Vec<&avt::Line>) {
    let lines: Vec<_> = terminal.screen().visible_lines().collect();
    let end = lines
        .iter()
        .rposition(|line| !line.text().trim().is_empty())
        .map_or(0, |last| last + 1);
    let first = end.saturating_sub(ROWS);
    (first, lines[first..end].to_vec())
}

// The CLI's input box: its top and bottom rules, with a prompt sign under the
// top one, and only a short footer without rules below it.
fn input_box(tail: &[&avt::Line]) -> Option<(usize, usize)> {
    let bottom = tail.iter().rposition(|line| rule(line))?;
    let top = tail[..bottom].iter().rposition(|line| rule(line))?;
    (tail.len() - bottom - 1 <= FOOTER_ROWS && top + 1 < bottom && prompt(tail[top + 1]))
        .then_some((top, bottom))
}

fn interrupts(footer: &[&avt::Line]) -> bool {
    footer
        .iter()
        .any(|line| line.text().contains("esc to interrupt"))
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

fn signs(line: &avt::Line) -> impl Iterator<Item = &avt::Cell> {
    line.cells()
        .iter()
        .filter(|cell| cell.width() > 0)
        .skip_while(|cell| cell.char() == ' ')
}

fn prompt(line: &avt::Line) -> bool {
    signs(line)
        .next()
        .is_some_and(|sign| matches!(sign.char(), '❯' | '>'))
}

fn empty_prompt(line: &avt::Line) -> bool {
    let mut cells = signs(line);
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
        // Output elsewhere leaves the old box unproven, and so do rows that
        // only scrolled. The box and footer written again prove it.
        let mut elsewhere = screen(&idle);
        elsewhere.reset();
        elsewhere.output(b"\x1b[Hupdated output");
        assert!(!elsewhere.shows_idle());
        assert!(!elsewhere.shows_empty_box());
        elsewhere.output(b"\x1b[30;1H\n");
        assert!(!elsewhere.shows_idle());
        elsewhere.output(format!("\x1b[H\x1b[2J{idle}").as_bytes());
        assert!(elsewhere.shows_idle());
        let mut redrawn = screen(&idle);
        redrawn.reset();
        redrawn.output(
            format!("\x1b[2;1H{RULE}\r\n❯\u{a0}\r\n{RULE}\r\n\x1b[2K? for shortcuts").as_bytes(),
        );
        assert!(redrawn.shows_idle());
        // Rows written before a scroll stay written in their new places.
        let mut scrolled = IdlePrompt::new(TerminalSize::new(60, 5).unwrap());
        scrolled.output(
            format!("older\r\n{RULE}\r\n❯\u{a0}\r\n{RULE}\r\n? for shortcuts\r\n").as_bytes(),
        );
        assert!(scrolled.shows_idle());
        // A scalar split between reads still draws the rule.
        let mut split = IdlePrompt::new(TerminalSize::new(60, 30).unwrap());
        let bytes = idle.as_bytes();
        for chunk in bytes.chunks(7) {
            split.output(chunk);
        }
        assert!(split.shows_idle());
    }

    #[test]
    fn only_the_footer_under_the_input_box_shows_a_turn() {
        // A reply quoting the hint nine rows from the bottom, then four rows
        // of output, the idle box and its footer.
        let quoted = format!(
            "Press esc to interrupt a turn.\r\none\r\ntwo\r\nthree\r\nfour\r\n{RULE}\r\n❯\u{a0}\r\n{RULE}\r\n  ? for shortcuts"
        );
        assert!(!screen(&quoted).shows_busy());
        assert!(screen(&quoted).shows_idle());
        let busy = format!("one\r\n{RULE}\r\n❯ next\r\nmore\r\n{RULE}\r\n  esc to interrupt");
        assert!(screen(&busy).shows_busy());
        assert!(!screen(&busy).shows_idle());
    }
}

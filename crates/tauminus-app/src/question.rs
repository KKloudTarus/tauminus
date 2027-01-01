// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a screen asks, to tell one question from another. No I/O.

use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher, Hash, Hasher as _};
use tauminus_domain::agent_launch::AgentCli;

/// A fingerprint of the question in its box ([`boxed`]), or of the whole text
/// of `screen` without one: whether an agent still asks what it did.
pub fn fingerprint(screen: &str) -> u64 {
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    if let Some(question) = boxed(screen) {
        return hasher.hash_one(question.0.replace('\n', " "));
    }
    let lines: Vec<&str> = screen.trim_end().lines().map(str::trim_end).collect();
    hasher.hash_one(lines)
}

/// A confirmation compares every cell in the active viewport. The passive
/// reader's guesses about dialog boundaries must never authorize a write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Shown {
    pub(crate) cli: Option<AgentCli>,
    fingerprint: u64,
}

impl Shown {
    pub(crate) fn new(terminal: &avt::Terminal, cli: Option<AgentCli>) -> Self {
        let mut hash = DefaultHasher::new();
        let alternate = terminal.active_screen_kind() == avt::ScreenKind::Alternate;
        (alternate, !alternate && terminal.first_row_continues()).hash(&mut hash);
        let rows: Vec<_> = terminal.screen().visible_lines().collect();
        let menu = cli.and_then(|cli| answer_slots(cli, &rows));
        let buttons = if cli == Some(AgentCli::OpenCode) {
            button_row(&rows)
        } else {
            None
        };
        (buttons, &menu).hash(&mut hash);
        let mut slots = Vec::new();
        for (row, line) in rows.iter().enumerate() {
            line.is_wrapped().hash(&mut hash);
            for col in 0..line.len() {
                let cell = line.cell_at(col);
                if let Some((ref answers, column)) = menu
                    && column == col
                    && answers.contains(&row)
                {
                    slots.push(cell);
                } else if cell != avt::Cell::default() {
                    // Erased padding can grow on resize. Printed spaces count.
                    if buttons == Some(row) && (5..5 + BUTTONS.len()).contains(&col) {
                        (row, col, cell.char()).hash(&mut hash);
                    } else {
                        (row, col, cell).hash(&mut hash);
                    }
                }
            }
        }
        // Keep even the mark and its padding. Only their order can change.
        slots.sort_by_key(avt::Cell::char);
        slots.hash(&mut hash);
        Self {
            cli,
            fingerprint: hash.finish(),
        }
    }
}

// OpenCode highlights one of these fixed buttons. Its key hints fit on
// the same row in a wide pane and on the next one in a narrow pane.
const BUTTONS: &str = " Allow once   Always allow   Reject ";

fn button_row(rows: &[&avt::Line]) -> Option<usize> {
    const HINTS: &str = "ctrl+f fullscreen  ⇆ select  enter confirm";
    let mut row = rows.iter().rposition(|line| line.text_len() != 0)?;
    if rows[row].text().trim() == "┃" {
        row = row.checked_sub(1)?;
    }
    let footer = rows[row].text();
    let before = footer.trim_end().strip_suffix(HINTS)?;
    if before.trim() == "┃" {
        row = row.checked_sub(1)?;
    }
    let text = rows[row].text();
    let rest = text.strip_prefix("  ┃  ")?.strip_prefix(BUTTONS)?;
    (rest.trim().is_empty() || rest.trim() == HINTS).then_some(row)
}

/// Only the selector column of a complete, trailing answer list can move.
/// A mark in a command above it, even in a quoted list, stays literal.
fn answer_slots(
    cli: AgentCli,
    rows: &[&avt::Line],
) -> Option<(std::ops::RangeInclusive<usize>, usize)> {
    let mut tail = rows
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, row)| row.text_len() != 0);
    let (mut last, line) = tail.next()?;
    let end = line.text();
    let (prefix, mark, count) = match cli {
        AgentCli::Codex | AgentCli::ClaudeCode => {
            let (footer, prefix, mark) = if cli == AgentCli::Codex {
                ("Press enter to confirm or esc to cancel", "", '›')
            } else {
                ("Esc to cancel · Tab to amend", " ", '❯')
            };
            if end.trim() != footer {
                return None;
            }
            let (row, no) = tail.next()?;
            last = row;
            let count = no
                .text()
                .trim_start_matches([' ', mark])
                .split_once(". No")?
                .0
                .parse::<usize>()
                .ok()?;
            if !(2..=4).contains(&count) {
                return None;
            }
            (prefix, mark, count)
        }
        AgentCli::GeminiCli => {
            if end.starts_with("Elapsed: ") {
                last = tail.next()?.0;
            } else if end.trim_end().ends_with("  sandbox") {
                let (_, border) = tail.next()?;
                if !border.text().starts_with("╰─") {
                    return None;
                }
                last = tail.next()?.0;
            }
            let question = rows[last.checked_sub(2)?].text();
            if !question.starts_with("│ Allow execution of: ") || !inner(&question).ends_with('?')
            {
                return None;
            }
            ("│ ", '●', 2)
        }
        _ => return None,
    };
    let first = last.checked_sub(count - 1)?;
    let mut selected = 0;
    for (index, row) in rows[first..=last].iter().enumerate() {
        if row.is_wrapped() {
            return None;
        }
        let text = row.text();
        let mut chars = text.strip_prefix(prefix)?.chars();
        match chars.next()? {
            ' ' => (),
            c if c == mark => selected += 1,
            _ => return None,
        }
        let answer = chars.as_str().strip_prefix(' ')?;
        if cli == AgentCli::GeminiCli {
            let label = inner(answer);
            if !matches!(
                (index, label),
                (0, "1. Yes, allow once" | "Yes, allow once")
                    | (1, "2. No (esc)" | "2. No" | "No (esc)" | "No")
            ) {
                return None;
            }
        } else {
            let expected = if index + 1 == count { "No" } else { "Yes" };
            if !answer.starts_with(&format!("{}. {expected}", index + 1)) {
                return None;
            }
        }
    }
    (selected == 1).then_some((first..=last, prefix.chars().count()))
}

/// The text of a question in a box, a line for each row. Two are equal however
/// they wrap between words.
#[derive(Debug, Clone)]
pub struct Question(String);

impl PartialEq for Question {
    fn eq(&self, other: &Self) -> bool {
        let spaced = |c| if c == '\n' { ' ' } else { c };
        self.0.chars().map(spaced).eq(other.0.chars().map(spaced))
    }
}

impl Question {
    /// Whether `now` can be this question drawn further, or cut for another
    /// width: one starts with the other, up to where either was shortened. A
    /// row can end at a space or inside a word, so only there do spaces not
    /// count.
    pub fn same_drawn(&self, now: &Self) -> bool {
        let kept = |text: &str| text.split('…').next().unwrap_or_default().trim_end().len();
        let mut before = &self.0[..kept(&self.0)];
        let mut now = &now.0[..kept(&now.0)];
        loop {
            // Up to the next character other than a space.
            let (a, b) = (before.trim_start(), now.trim_start());
            let (Some(x), Some(y)) = (a.chars().next(), b.chars().next()) else {
                return true;
            };
            let gaps = (
                &before[..before.len() - a.len()],
                &now[..now.len() - b.len()],
            );
            let wraps = gaps.0.contains('\n') || gaps.1.contains('\n');
            if x != y || (gaps.0 != gaps.1 && !wraps) {
                return false;
            }
            before = &a[x.len_utf8()..];
            now = &b[y.len_utf8()..];
        }
    }
}

/// The question in the box with the last marked or numbered answer, so neither
/// the selection, nor what is outside the box, nor a wrap between words changes
/// it: the text above numbered answers, or all of the box, as without numbers a
/// command can look like an answer. `None` without such a box, or with an answer
/// below it that has none.
pub fn boxed(screen: &str) -> Option<Question> {
    let lines: Vec<&str> = screen.lines().collect();
    let last = lines
        .iter()
        .rposition(|line| marked_answer(inner(line).trim()))?;
    let top = lines[..=last]
        .iter()
        .rposition(|line| !bordered(line))
        .map_or(0, |edge| edge + 1);
    let rows = lines[top..].iter().take_while(|line| bordered(line));
    let rows: Vec<&str> = rows.map(|line| inner(line).trim()).collect();
    let marked = rows.iter().position(|row| marked_answer(row))?;
    let numbered = unmarked(rows[marked]).starts_with(|c: char| c.is_ascii_digit());
    let end = if numbered { marked } else { rows.len() };
    let text: Vec<&str> = rows[..end]
        .iter()
        .map(|row| {
            if marked_answer(row) {
                unmarked(row)
            } else {
                row
            }
        })
        .collect();
    let text = text.join("\n").trim().to_owned();
    (!text.is_empty()).then_some(Question(text))
}

const MARKS: [char; 4] = ['❯', '›', '>', '●'];

/// A row of a box without its borders.
fn inner(line: &str) -> &str {
    let line = line.trim();
    let line = line.strip_prefix(['│', '┃']).unwrap_or(line);
    line.trim_end_matches(['│', '┃']).trim_end()
}

fn bordered(line: &str) -> bool {
    line.trim_start().starts_with(['│', '┃'])
}

fn unmarked(row: &str) -> &str {
    row.trim_start_matches(MARKS).trim_start()
}

fn marked_answer(line: &str) -> bool {
    let rest = unmarked(line);
    let digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let unnumbered = digits
        .strip_prefix('.')
        .filter(|_| digits.len() < rest.len())
        .unwrap_or(rest);
    unnumbered.len() < line.len() && answer(unnumbered.trim_start())
}

fn answer(line: &str) -> bool {
    let line = line.to_lowercase();
    ["yes", "no", "allow", "deny"]
        .iter()
        .filter_map(|word| line.strip_prefix(word))
        .any(|rest| !rest.starts_with(char::is_alphanumeric))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_told_apart_by_its_words() {
        let ask = |lines: &str| boxed(&format!("{lines}\n│ ● 1. Yes, allow once │\n│   2. No"));
        let spaced = ask("│ Allow execution of: printf 'a b'?");
        assert!(spaced.is_some());
        assert_ne!(spaced, ask("│ Allow execution of: printf 'ab'?"));
        assert_eq!(
            spaced,
            ask("│ Allow execution of:   │\n│ printf 'a b'?   │")
        );
        let first = ask("│ Do you want to proceed?\n│ node first.js");
        assert_ne!(first, ask("│ Do you want to proceed?\n│ node second.js"));
    }

    #[test]
    fn a_selection_that_moves_past_a_wrapped_answer_is_the_same_question() {
        let ask = |command: &str, answers: &str| {
            boxed(&format!(
                "╭───╮\n│ Allow execution of: {command}? │\n{answers}\n╰───╯"
            ))
        };
        let yes =
            "│ ● Yes, allow it now and for │\n│   the rest of this session  │\n│   No, cancel │";
        let no =
            "│   Yes, allow it now and for │\n│   the rest of this session  │\n│ ● No, cancel │";
        let ping = ask("ping", yes);
        assert!(ping.is_some());
        assert_eq!(ping, ask("ping", no));
        assert_ne!(ping, ask("date", no));
    }

    #[test]
    fn a_command_is_not_cut_off_with_the_answers() {
        let ask = |command: &str| {
            boxed(&format!(
                "│ Do you want to proceed?\n│ Allow execution of: {command}\n│ ● Yes, allow once\n│   No"
            ))
        };
        assert!(ask("ping").is_some());
        assert_ne!(ask("ping"), ask("date"));
        // Nor is an earlier box the question of a dialog without one.
        let below = "│ Previous question?\n│ 1. Yes\n\nRun ping?\n› 1. Yes\n  2. No";
        assert_eq!(boxed(below), None);
    }

    #[test]
    fn without_a_box_the_whole_text_counts() {
        let ask = |command: &str| format!("Run this?\n  $ {command}\n› 1. Yes\n  2. No\n\n");
        assert_eq!(boxed(&ask("ping")), None);
        assert_eq!(
            fingerprint(&ask("ping")),
            fingerprint(ask("ping").trim_end())
        );
        assert_ne!(fingerprint(&ask("ping")), fingerprint(&ask("date")));
    }
}

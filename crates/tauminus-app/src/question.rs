// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a screen asks, to tell one question from another. No I/O.

use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};

/// A fingerprint of the question in its box ([`boxed`]), or of the whole text
/// of `screen` without one: whether an agent still asks what it did.
pub fn fingerprint(screen: &str) -> u64 {
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    if let Some(question) = boxed(screen) {
        return hasher.hash_one(question);
    }
    let lines: Vec<&str> = screen.trim_end().lines().map(str::trim_end).collect();
    hasher.hash_one(lines)
}

/// A fingerprint of all that `screen` shows, for a confirmation: no row is left
/// out, as the active dialog, its answers and its command can each be somewhere
/// else than they seem. Only for a dialog in a box ([`boxed`]) it is the same
/// with another answer marked, more time elapsed or a box of another width.
pub fn shown(screen: &str) -> u64 {
    let lines = screen.trim_end().lines();
    let mut rows: Vec<String> = lines.map(|line| line.trim_end().to_owned()).collect();
    let mut mark = String::new();
    if boxed(screen).is_some() {
        if rows.last().is_some_and(|row| elapsed(row)) {
            rows.pop();
            let end = rows.iter().rposition(|row| !row.is_empty());
            rows.truncate(end.map_or(0, |last| last + 1));
        }
        for row in &mut rows {
            if !row.is_empty() && row.chars().all(|c| ('\u{2500}'..='\u{257f}').contains(&c)) {
                "─".clone_into(row);
            } else if bordered(row)
                && let Some(text) = row.strip_suffix(['│', '┃'])
            {
                *row = format!("{} │", text.trim_end());
            }
        }
        // With two marks, one can be part of a command.
        let mut marked = rows.iter_mut().filter(|row| !selection(row).is_empty());
        if let (Some(row), None) = (marked.next(), marked.next()) {
            selection(row).clone_into(&mut mark);
            *row = row.replacen(&mark, &" ".repeat(mark.chars().count()), 1);
        }
    }
    BuildHasherDefault::<DefaultHasher>::default().hash_one((mark, rows))
}

/// The question in the box with the last marked or numbered answer, so neither
/// the selection, nor what is outside the box, nor a wrap between words changes
/// it: the text above numbered answers, or all of the box, as without numbers a
/// command can look like an answer. `None` without such a box, or with an answer
/// below it that has none.
pub fn boxed(screen: &str) -> Option<String> {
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
    let text = text.join(" ").trim().to_owned();
    (!text.is_empty()).then_some(text)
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

/// A last row that only tells how long the question waits.
fn elapsed(row: &str) -> bool {
    row.trim_start()
        .strip_prefix("Elapsed:")
        .is_some_and(|time| time.chars().all(|c| " 0123456789:.hms".contains(c)))
}

fn unmarked(row: &str) -> &str {
    row.trim_start_matches(MARKS).trim_start()
}

/// The mark of a selected answer in a box, or nothing.
fn selection(row: &str) -> &str {
    let words = inner(row).trim_start();
    let mark = words.len() - words.trim_start_matches(MARKS).len();
    if bordered(row) && marked_answer(words) {
        &words[..mark]
    } else {
        ""
    }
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

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a screen asks, to tell one question from another. No I/O.

use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};

/// A fingerprint of the question in its box ([`boxed`]), or of the whole text
/// of `screen` without one.
pub fn fingerprint(screen: &str) -> u64 {
    let hasher = BuildHasherDefault::<DefaultHasher>::default();
    match boxed(screen) {
        Some(question) => hasher.hash_one(question),
        None => {
            let lines: Vec<&str> = screen.trim_end().lines().map(str::trim_end).collect();
            hasher.hash_one(lines)
        }
    }
}

/// The question in the last box with a marked or numbered answer: the text
/// above its answers, so neither the selection, nor what is outside the box,
/// nor a wrap between words changes it. `None` without such a box.
pub fn boxed(screen: &str) -> Option<String> {
    let bordered = |line: &str| line.trim_start().starts_with(['│', '┃']);
    let lines: Vec<&str> = screen.lines().collect();
    let last = lines
        .iter()
        .rposition(|line| bordered(line) && marked_answer(inner(line).trim()))?;
    let top = lines[..last]
        .iter()
        .rposition(|line| !bordered(line))
        .map_or(0, |edge| edge + 1);
    let text: Vec<&str> = lines[top..=last].iter().map(|line| inner(line)).collect();
    let marked = text.iter().position(|line| marked_answer(line.trim()))?;
    // Without numbers only the selected answer is marked: those above it are
    // as far in as its words, and so are the lines they wrap onto.
    let label = column(text[marked]);
    let words = text[marked].trim_start().trim_start_matches(MARKS);
    let numbered = words.trim_start().starts_with(|c: char| c.is_ascii_digit());
    let mut end = marked;
    for at in (0..marked).rev().take_while(|_| !numbered) {
        let line = text[at].trim();
        let answers = answer(line);
        if line.is_empty() || line.ends_with('?') || !(answers || column(text[at]) >= label) {
            break;
        }
        if answers {
            end = at;
        }
    }
    let text: Vec<&str> = text[..end].iter().map(|line| line.trim()).collect();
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

/// Where the words of a row start, after the mark of a selected answer.
fn column(line: &str) -> usize {
    let words = line.trim_start().trim_start_matches(MARKS).trim_start();
    line.chars().count() - words.chars().count()
}

fn marked_answer(line: &str) -> bool {
    let rest = line.trim_start_matches(MARKS).trim_start();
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
    fn a_wrapped_answer_is_no_part_of_the_question() {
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
        assert_eq!(ping.as_deref(), Some("Allow execution of: ping?"));
        assert_eq!(ping, ask("ping", no));
        assert_ne!(ping, ask("date", no));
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

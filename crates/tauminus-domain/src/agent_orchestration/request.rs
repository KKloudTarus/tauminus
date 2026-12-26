// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The names of task worktrees.

/// Task names are single Git branch and directory components.
#[must_use]
pub fn valid_task_name(name: &str) -> bool {
    name.len() <= 64
        && name
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_task_name_is_one_branch_and_folder_component() {
        for name in ["a", "7", "review-42", "A_b-c", &"x".repeat(64)] {
            assert!(valid_task_name(name), "{name}");
        }
        for name in [
            "",
            "-a",
            "_a",
            "../task",
            "a/b",
            "a b",
            "a.b",
            "a\n",
            "caf\u{e9}",
            &"x".repeat(65),
        ] {
            assert!(!valid_task_name(name), "{name:?}");
        }
    }
}

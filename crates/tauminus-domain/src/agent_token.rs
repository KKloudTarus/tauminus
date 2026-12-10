// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a token may hold before it leaves the vault for a CLI (spec 29-R1,
//! 27-R9).

/// Longest token handed to a CLI.
pub const MAX_TOKEN_BYTES: usize = 4096;

/// Whether `text` can be written as a token: 1 to [`MAX_TOKEN_BYTES`]
/// printable ASCII bytes with no space, quote, backslash or `$`, so it stays
/// one literal word in JSON and dotenv without escaping. O(n).
#[must_use]
pub fn is_token_text(text: &str) -> bool {
    !text.is_empty()
        && text.len() <= MAX_TOKEN_BYTES
        && text
            .bytes()
            .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\'' | b'\\' | b'$' | b'`'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_is_one_word_that_needs_no_escaping() {
        assert!(is_token_text("sk-proj_ABC.def/+=~"));
        assert!(is_token_text(&"a".repeat(MAX_TOKEN_BYTES)));
        for bad in [
            "",
            "two words",
            "line\nbreak",
            "quote\"",
            "single'",
            "back\\slash",
            "$HOME",
            "`id`",
            "caf\u{e9}",
        ] {
            assert!(!is_token_text(bad), "{bad:?}");
        }
        assert!(!is_token_text(&"a".repeat(MAX_TOKEN_BYTES + 1)));
    }
}

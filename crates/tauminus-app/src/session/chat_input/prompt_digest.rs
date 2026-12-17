// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pairs a start the CLI reports with the Enter that submitted its prompt.
//! Both sides keep only a digest of the text.
use sha2::{Digest as _, Sha256};
use zeroize::Zeroize as _;

/// A digest of a prompt's text, without the blanks at either end.
#[derive(Clone, Copy, Eq, PartialEq)]
pub struct PromptDigest([u8; 32]);

impl std::fmt::Debug for PromptDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PromptDigest(..)")
    }
}

/// Digests a prompt one scalar at a time, so a report can be digested while
/// it is read.
#[derive(Default)]
pub struct PromptDigester {
    hasher: Sha256,
    text: bool,
    // Blanks after the text so far, taken in only if more text follows.
    blanks: Vec<u8>,
}

impl std::fmt::Debug for PromptDigester {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PromptDigester(..)")
    }
}

impl PromptDigester {
    pub fn push(&mut self, ch: char) {
        let mut buffer = [0; 4];
        let bytes = ch.encode_utf8(&mut buffer).as_bytes();
        if blank(ch) {
            if self.text {
                self.blanks.extend_from_slice(bytes);
            }
            return;
        }
        self.text = true;
        self.hasher.update(&self.blanks);
        self.blanks.zeroize();
        self.hasher.update(bytes);
    }

    #[must_use]
    pub fn finish(mut self) -> PromptDigest {
        self.blanks.zeroize();
        PromptDigest(self.hasher.finalize().into())
    }

    pub fn digest(text: impl IntoIterator<Item = char>) -> PromptDigest {
        let mut digester = Self::default();
        text.into_iter().for_each(|ch| digester.push(ch));
        digester.finish()
    }
}

// The CLI may trim these from either end of a prompt.
pub(super) fn blank(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_blanks_at_either_end_are_left_out() {
        let digest = |text: &str| PromptDigester::digest(text.chars());
        assert_eq!(digest("fix\nlint"), digest(" \u{feff}fix\nlint\n\u{3000}"));
        assert_ne!(digest("fix\nlint"), digest("fix lint"));
        assert_ne!(digest("fix"), digest("fix."));
        assert_eq!(digest(""), digest(" \n "));
    }
}

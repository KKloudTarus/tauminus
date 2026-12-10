// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::VecDeque;
use tauminus_domain::TerminalSize;

/// Remember only backslash positions in the known text before the cursor. Erasing
/// ordinary characters can expose a backslash across any number of PTY writes.
#[derive(Default)]
pub(super) struct RawDraft {
    length: usize,
    backslashes: VecDeque<usize>,
    size: TerminalSize,
}

impl RawDraft {
    pub(super) fn new(size: TerminalSize) -> Self {
        Self {
            size,
            ..Self::default()
        }
    }

    pub(super) fn resize(&mut self, size: TerminalSize) {
        self.size = size;
    }

    pub(super) fn forget_prefix(&mut self) {
        self.length = 0;
        self.backslashes.clear();
    }

    fn insert(&mut self, byte: u8) {
        if byte == b'\\' {
            if self.backslashes.len() == 128 {
                self.backslashes.pop_front();
            }
            self.backslashes.push_back(self.length);
        }
        self.length = self.length.saturating_add(1);
    }

    fn erase(&mut self) -> bool {
        self.length = self.length.saturating_sub(1);
        if self.backslashes.back() == Some(&self.length) {
            self.backslashes.pop_back();
            return true;
        }
        false
    }

    /// Returns true only for a carriage return counted as a submission.
    pub(super) fn key(&mut self, byte: u8) -> bool {
        match byte {
            b'\r' => {
                if !self.erase() {
                    self.forget_prefix();
                    return true;
                }
                self.insert(b'\n');
            }
            0x08 | 0x7f => {
                self.erase();
            }
            b'\n' | b' '..=b'~' => self.insert(byte),
            // A cursor command or an unknown grapheme edit breaks the known suffix.
            _ => self.forget_prefix(),
        }
        false
    }

    pub(super) fn paste(&mut self, body: &[u8]) {
        // Claude 2.1.286 collapses long pastes into an editable placeholder.
        // Allow only text whose normalized size fits its inline limits.
        let max_breaks = usize::from(self.size.rows().saturating_sub(10).min(2));
        let mut breaks = 0;
        let mut length = 0;
        let Ok(text) = std::str::from_utf8(body) else {
            self.forget_prefix();
            return;
        };
        let mut chars = text.chars().peekable();
        while let Some(mut ch) = chars.next() {
            if ch == '\r' {
                chars.next_if_eq(&'\n');
                ch = '\n';
            }
            breaks += usize::from(ch == '\n');
            length += if ch == '\t' { 4 } else { ch.len_utf16() };
            if length > 800 || breaks > max_breaks {
                self.forget_prefix();
                return;
            }
            match ch {
                '\n' | ' '..='~' => self.insert(ch as u8),
                '\t' => self.length = self.length.saturating_add(4),
                _ => self.forget_prefix(),
            }
        }
    }
}

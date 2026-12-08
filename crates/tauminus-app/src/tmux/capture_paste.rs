// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use vte::{Params, Parser, Perform};

/// During a capture, the screen replaces ordinary output. On older tmux its rows
/// omit mode changes. Read only this capture's pane events to restore DECSET 2004.
#[derive(Default)]
pub(super) struct CapturePaste {
    parser: Parser,
    mode: PasteMode,
}

impl CapturePaste {
    pub(super) fn native_mode(&mut self, on: bool) {
        self.mode.on = Some(on);
    }

    pub(super) fn feed(&mut self, bytes: &[u8]) {
        // CR, LF and TAB do not finish a pending control sequence.
        let end = bytes
            .iter()
            .rposition(|b| !matches!(b, b'\r' | b'\n' | b'\t'));
        if let Some(end) = end {
            let (before, suffix) = bytes.split_at(end + 1);
            let (last, prefix) = before.split_last().expect("last non-layout byte");
            self.parser.advance(&mut self.mode, prefix);
            // A trailing fragment might be a reset split across the redraw.
            self.mode.complete = false;
            self.parser
                .advance(&mut self.mode, std::slice::from_ref(last));
            self.mode.complete &= last.is_ascii_graphic() || *last == b' ' || *last >= 0x80;
            self.parser.advance(&mut self.mode, suffix);
        } else {
            self.parser.advance(&mut self.mode, bytes);
        }
    }

    pub(super) fn observed(&self) -> Option<bool> {
        self.mode.complete.then_some(self.mode.on).flatten()
    }

    #[cfg(test)]
    pub(super) fn enabled(&self) -> bool {
        self.observed() == Some(true)
    }
}

#[derive(Default)]
struct PasteMode {
    on: Option<bool>,
    complete: bool,
}

impl Perform for PasteMode {
    fn print(&mut self, _: char) {
        self.complete = true;
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        self.complete = true;
        if ignore || (intermediates.is_empty() && matches!(byte, b'c' | b'8')) {
            self.on = None;
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        self.complete = true;
        if ignore || (intermediates == b"!" && action == 'p') {
            self.on = None;
        } else if intermediates == b"?" {
            for param in params {
                match (param, action) {
                    ([2004], 'h') => self.on = Some(true),
                    ([2004], 'l') => self.on = Some(false),
                    ([2004], 'r') | ([47 | 1047 | 1048 | 1049], 'h' | 'l' | 'r') => self.on = None,
                    _ => {}
                }
            }
        }
    }
}

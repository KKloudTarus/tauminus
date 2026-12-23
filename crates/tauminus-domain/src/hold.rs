// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The protocol between a session holder and the app (ADR 0053).
//!
//! A holder is one small process per terminal session. It owns the PTY and
//! the program, so both outlive the app. The app connects over a private
//! socket, proves it knows the session's secret, and attaches. The same
//! frames travel over a local socket and over an SSH channel.
//!
//! Everything here is pure: bytes in, values out. Holders of different
//! releases stay alive side by side, so `HELLO`, `PROOF`, `INFO`, `KILL` and
//! `EXIT` never change, unknown frame types and unknown fields are skipped,
//! and the version number moves only when the framing does.

mod fields;
mod frame;
mod launch;
mod proof;

pub use fields::Malformed;
pub use frame::{
    Attach, Attached, Control, Decoder, Details, Exit, Frame, FrameError, Hello, Info, MAX_CHUNK,
    MAX_PAYLOAD, Resume, SessionState, Signal, StartFailure, Upgrade,
};
pub use launch::{Launch, Launched, Profile, Rgb};
pub use proof::{Nonce, Role, Secret, Side};

use std::fmt;
use std::str::FromStr;

/// The oldest and newest framing this build speaks.
pub const VERSIONS: (u16, u16) = (1, 1);

/// Named abilities a peer may have. A peer uses one only after the other side
/// listed it.
pub mod feature {
    /// The holder replaces its own program on `UPGRADE`.
    pub const UPGRADE: &str = "upgrade";
}

/// Holders one account may have on one machine.
pub const MAX_HOLDERS: usize = 128;
/// The longest socket path every supported system accepts.
pub const MAX_SOCKET_PATH: usize = 100;
/// The folder of a Linux user's holders, after the home folder. A folder per
/// machine follows, since several machines can share one home folder.
pub const LINUX_FOLDER: &str = ".local/state/tauminus/hold";
/// The folder of a macOS user's holders, after the home folder.
pub const MACOS_FOLDER: &str = "Library/Application Support/Tauminus/hold";

/// Bytes a client may have received without acknowledging them.
pub const WINDOW: u32 = 256 * 1024;
/// The least window a client may ask for.
pub const MIN_WINDOW: u32 = 16 * 1024;
/// The newest output a holder keeps, for a viewer that returns shortly.
pub const RING: usize = 512 * 1024;
/// Input waiting for the program to read it.
pub const INPUT_QUEUE: usize = 1024 * 1024;

/// Names one session for its whole life, on every machine and in every run of
/// the app: 128 random bits, chosen by the app before the holder starts.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HeldId([u8; 16]);

impl HeldId {
    pub const fn from_bytes(bytes: [u8; 16]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Display for HeldId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.iter().try_for_each(|byte| write!(f, "{byte:02x}"))
    }
}

impl fmt::Debug for HeldId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl FromStr for HeldId {
    type Err = Malformed;

    /// Accepts exactly what `Display` writes, so a file name maps to one id.
    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let digits = text.as_bytes();
        if digits.len() != 32 {
            return Err(Malformed);
        }
        let mut bytes = [0; 16];
        for (byte, pair) in bytes.iter_mut().zip(digits.as_chunks::<2>().0) {
            let digit = |d: u8| match d {
                b'0'..=b'9' => Ok(d - b'0'),
                b'a'..=b'f' => Ok(d - b'a' + 10),
                _ => Err(Malformed),
            };
            *byte = digit(pair[0])? << 4 | digit(pair[1])?;
        }
        Ok(Self(bytes))
    }
}

#[cfg(test)]
mod tests;

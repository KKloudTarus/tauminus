// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `tauminus-guard journal [--generation <n> --offset <n>]`: what the
//! desktop runs over one exec channel per host to read the hook journal
//! (ADR 0037, D47).
//!
//! On start, under `journal.lock` exclusive, it repairs a missing journal
//! and rotates one over 8 MiB. It then prints one start line,
//! `{"start":"continue"}` or `{"start":"restart"}`, followed by the
//! journal's bytes from the stored position on, and follows the file as
//! hooks append to it:
//!
//! - The same generation continues at its offset. One generation behind
//!   prints the rest of the previous file, then the current file from its
//!   header. Anything else restarts: both files from their start, and the
//!   host's sessions are stale until their next event.
//! - A rotation while it follows, its own at 8 MiB or another device's,
//!   prints the rest of the old file and then the new file from its header.
//! - Once it first reaches the end of the current file, it prints
//!   `{"caught_up":true}`: the lines since the stored position are read.
//! - Between two files it prints a newline if the first did not end with
//!   one, so a torn last line never runs into the next header.
//!
//! The reader tracks its position from the header lines and the line
//! lengths. It stops when stdin closes or stdout fails.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tauminus_domain::agent_journal::{
    CAUGHT_UP, Position, ROTATE_AT, ReadFrom, START_CONTINUE, START_RESTART,
};

use crate::journal::{Header, Journal, LOCK_WAIT, Refused, now_ms, read_header};

/// How often a quiet journal is checked for new lines and rotation.
pub(crate) const POLL: Duration = Duration::from_millis(100);
/// The read buffer.
const CHUNK: usize = 64 * 1024;

/// Why the stream ended.
#[derive(Debug)]
pub(crate) enum Ended {
    /// Stdin closed, or stdout failed: the desktop went away.
    Closed,
    /// `journal.lock` stayed held past the wait on start.
    Busy,
    Refused(Refused),
}

impl From<Refused> for Ended {
    fn from(refused: Refused) -> Self {
        Self::Refused(refused)
    }
}

/// The open file being printed, and what was printed of it.
struct Reading {
    file: File,
    inode: u64,
    /// The last byte printed, to end a torn line before the next file.
    last: Option<u8>,
    /// The read buffer, kept across polls.
    buffer: Vec<u8>,
}

impl Reading {
    fn new(file: File) -> io::Result<Self> {
        let inode = file.metadata()?.ino();
        Ok(Self {
            file,
            inode,
            last: None,
            buffer: vec![0_u8; CHUNK],
        })
    }

    /// Prints from the file's position to its end. Returns the bytes
    /// printed. O(bytes).
    fn drain(&mut self, out: &mut impl Write) -> Result<usize, Ended> {
        let mut total = 0;
        loop {
            let read = self.file.read(&mut self.buffer).map_err(Refused::Io)?;
            if read == 0 {
                return Ok(total);
            }
            out.write_all(&self.buffer[..read])
                .map_err(|_| Ended::Closed)?;
            self.last = Some(self.buffer[read - 1]);
            total += read;
        }
    }

    /// Ends a torn last line, so the next file's header starts a line. Only
    /// once: a retry after a busy lock prints no blank line.
    fn finish(&mut self, out: &mut impl Write) -> Result<(), Ended> {
        if self.last.is_some_and(|b| b != b'\n') {
            out.write_all(b"\n").map_err(|_| Ended::Closed)?;
            self.last = Some(b'\n');
        }
        Ok(())
    }
}

/// Streams the journal to `out` from `from` until `stop` is set or `out`
/// fails.
pub(crate) fn run(
    journal: &Journal,
    from: Option<Position>,
    out: &mut impl Write,
    stop: &AtomicBool,
) -> Result<(), Ended> {
    journal.prepare()?;
    let lock = journal
        .lock_exclusive(Instant::now() + LOCK_WAIT)
        .ok_or(Ended::Busy)?;
    journal.repair(now_ms())?;
    let mut current = open(journal)?;
    if current.metadata().map_err(Refused::Io)?.len() > ROTATE_AT {
        journal.rotate(now_ms())?;
        current = open(journal)?;
    }
    let header = read_header(&mut current)?;
    let previous = journal.open_read(&journal.previous())?;
    let plan = checked(
        ReadFrom::plan(from, header.generation),
        &mut current,
        previous.as_ref(),
    );
    drop(lock);

    let start = if plan == ReadFrom::Restart {
        START_RESTART
    } else {
        START_CONTINUE
    };
    out.write_all(start).map_err(|_| Ended::Closed)?;
    let mut reading = match plan {
        ReadFrom::Current { offset } => {
            seek(&mut current, offset)?;
            Reading::new(current).map_err(Refused::Io)?
        }
        ReadFrom::Previous { offset } => {
            let mut old = Reading::new(previous.ok_or(Refused::NoHeader)?).map_err(Refused::Io)?;
            seek(&mut old.file, offset)?;
            old.drain(out)?;
            old.finish(out)?;
            seek(&mut current, 0)?;
            Reading::new(current).map_err(Refused::Io)?
        }
        ReadFrom::Restart => {
            if let Some(file) = previous {
                let mut old = Reading::new(file).map_err(Refused::Io)?;
                seek(&mut old.file, 0)?;
                old.drain(out)?;
                old.finish(out)?;
            }
            seek(&mut current, 0)?;
            Reading::new(current).map_err(Refused::Io)?
        }
    };
    follow(journal, &mut reading, out, stop)
}

/// Prints what hooks append, and moves to the new file after a rotation.
fn follow(
    journal: &Journal,
    reading: &mut Reading,
    out: &mut impl Write,
    stop: &AtomicBool,
) -> Result<(), Ended> {
    let mut caught_up = false;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Err(Ended::Closed);
        }
        if reading.drain(out)? > 0 {
            out.flush().map_err(|_| Ended::Closed)?;
            continue;
        }
        // Once, at the first end of the file, and never after a torn line:
        // the marker must start a line of its own.
        if !caught_up && reading.last.is_none_or(|b| b == b'\n') {
            out.write_all(CAUGHT_UP).map_err(|_| Ended::Closed)?;
            out.flush().map_err(|_| Ended::Closed)?;
            caught_up = true;
        }
        let path_inode = std::fs::symlink_metadata(journal.current())
            .ok()
            .map(|meta| meta.ino());
        if path_inode != Some(reading.inode) {
            // Rotated, or cut between the two renames of a rotation. Print
            // the rest of the old file, then the current one from its start.
            reading.drain(out)?;
            reading.finish(out)?;
            let mut file = if let Some(file) = journal.open_read(&journal.current())? {
                file
            } else {
                let Some(lock) = journal.lock_exclusive(Instant::now() + LOCK_WAIT) else {
                    pause();
                    continue;
                };
                journal.repair(now_ms())?;
                drop(lock);
                open(journal)?
            };
            seek(&mut file, 0)?;
            *reading = Reading::new(file).map_err(Refused::Io)?;
            continue;
        }
        let size = reading.file.metadata().map_err(Refused::Io)?.len();
        if size > ROTATE_AT
            && let Some(lock) = journal.lock_exclusive(Instant::now() + LOCK_WAIT)
        {
            // Another device may have rotated while this one waited.
            let same = std::fs::symlink_metadata(journal.current())
                .is_ok_and(|meta| meta.ino() == reading.inode);
            if same {
                journal.rotate(now_ms())?;
            }
            drop(lock);
            continue;
        }
        out.flush().map_err(|_| Ended::Closed)?;
        pause();
    }
}

/// The plan, or a restart when the stored offset does not fit the file it
/// names: past its end, or inside its header.
fn checked(plan: ReadFrom, current: &mut File, previous: Option<&File>) -> ReadFrom {
    let fits = |file: &File, offset: u64, generation: Option<u64>| -> bool {
        let Ok(mut file) = file.try_clone() else {
            return false;
        };
        let Ok(header) = read_header(&mut file) else {
            return false;
        };
        let Ok(start) = file.stream_position() else {
            return false;
        };
        let Ok(meta) = file.metadata() else {
            return false;
        };
        generation.is_none_or(|g| g == header.generation) && offset >= start && offset <= meta.len()
    };
    match plan {
        ReadFrom::Current { offset } if fits(current, offset, None) => plan,
        ReadFrom::Previous { offset } => {
            let generation = header_generation(current).and_then(|g| g.checked_sub(1));
            match (previous, generation) {
                (Some(file), Some(g)) if fits(file, offset, Some(g)) => plan,
                _ => ReadFrom::Restart,
            }
        }
        _ => ReadFrom::Restart,
    }
}

fn header_generation(file: &File) -> Option<u64> {
    let mut file = file.try_clone().ok()?;
    read_header(&mut file)
        .ok()
        .map(|Header { generation, .. }| generation)
}

fn open(journal: &Journal) -> Result<File, Refused> {
    journal
        .open_read(&journal.current())?
        .ok_or(Refused::NoHeader)
}

fn seek(file: &mut File, offset: u64) -> Result<(), Refused> {
    file.seek(SeekFrom::Start(offset))?;
    Ok(())
}

fn pause() {
    // The helper has no async runtime; this thread only waits.
    #[expect(clippy::disallowed_methods, reason = "no async runtime in the helper")]
    thread::sleep(POLL);
}

#[cfg(test)]
mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the folder of holders says: which sessions live, which ended, and
//! which were lost. Reading it is also when files of dead holders go.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use nix::sys::signal::Signal;
use nix::unistd::Pid;
use serde::Serialize;
use tauminus_domain::hold::{Decoder, Frame, HeldId, Hello, Nonce, SessionState, VERSIONS};

use super::place::{self, Files, Known, Record};
use crate::sys::{self, Lock};

/// How long a holder may take to answer. It never blocks, so a slower one is
/// stopped or the machine is overloaded.
const ANSWER: Duration = Duration::from_secs(1);
/// How long a record nobody asked for stays, after its end was known.
const OLD: u64 = 30 * 24 * 60 * 60 * 1000;
/// Short lists include older records up to this size.
const MOST: usize = 512;
/// How long forgetting a session waits for a list that has its lock.
const MOMENT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum State {
    /// The holder listens, and its program has not started.
    Waiting,
    Running,
    /// The program ended, and the holder keeps its last screen.
    Exited,
    /// The program ended, and only the record is left.
    Ended,
    /// The holder is gone and nothing says how the program ended.
    Lost,
    /// The holder is gone, and its program goes on without a terminal.
    Orphaned,
    /// The holder lives and does not answer. Nothing may start in its place.
    Unreachable,
}

#[derive(Debug, Serialize)]
pub(super) struct Entry {
    pub(super) id: String,
    pub(super) state: State,
    /// The machine started again since.
    pub(super) restarted: bool,
    /// Where its holder listens, for an app on another machine.
    pub(super) socket: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) record: Option<Record>,
}

#[derive(Debug, Serialize)]
struct Place {
    folder: String,
    missing: bool,
}

/// Every session in `folder`, and whether there are more. Holders are asked
/// one after another, all within [`ANSWER`] of the start.
pub(super) fn entries(folder: &Path) -> io::Result<(Vec<Entry>, bool)> {
    match std::fs::symlink_metadata(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok((Vec::new(), false)),
        found => found?,
    };
    check(folder)?;
    let (ids, more) = place::ids(folder, MOST)?;
    let boot = place::boot();
    let until = Instant::now() + ANSWER;
    // A stopped holder must not hide the ones after it, so each gets at least
    // a moment.
    let least = Duration::from_millis(50);
    let entries = ids
        .into_iter()
        .filter_map(|id| {
            let until = until.max(Instant::now() + least);
            entry(&Files::new(folder, id), id, &boot, until)
        })
        .collect();
    Ok((entries, more))
}

fn check(folder: &Path) -> io::Result<()> {
    sys::check_folder(folder, sys::euid()).map_err(|_| {
        let reason = "must be a folder only its owner can open";
        io::Error::new(io::ErrorKind::PermissionDenied, reason)
    })
}

fn entry(files: &Files, id: HeldId, boot: &str, until: Instant) -> Option<Entry> {
    let made = |state, record: Option<Record>| Entry {
        id: id.to_string(),
        state,
        socket: files.socket().to_string_lossy().into_owned(),
        restarted: record
            .as_ref()
            .is_some_and(|record| !place::same_boot(&record.boot, boot)),
        record,
    };
    let mut lock = None;
    if files.lock().exists() {
        let mut state = State::Unreachable;
        let _ = within(until.saturating_duration_since(Instant::now()), || {
            lock = files.try_lock()?;
            // Nobody answers either while another list looks at a dead
            // holder. That one has the lock only for a moment.
            if lock.is_none() {
                state = answer(files, id, until);
            }
            Ok(lock.is_some() || state != State::Unreachable)
        });
        if lock.is_none() {
            return Some(made(state, files.known().record()));
        }
    }
    // Its lock file may have been removed while it runs.
    if files.listens() {
        return Some(made(answer(files, id, until), files.known().record()));
    }
    let mut known = files.known();
    let now = place::now_ms();
    if let Some(lock) = lock {
        let mut noted = true;
        if let Known::Record(record) = &mut known
            && record.exit.is_none()
            && record.lost.is_none()
        {
            record.lost = Some(now);
            // Only under the lock: a session that is forgotten in between
            // would be back.
            noted = files.note_record(record).is_ok();
        }
        // The next list tries again while the lock file is there.
        if noted {
            files.remove(lock, true);
        }
    }
    let record = match known {
        // Its program never ran.
        Known::Nothing => return None,
        Known::Broken => return Some(made(State::Lost, None)),
        Known::Record(record) => *record,
    };
    let known = record.exit.map_or(record.lost, |exit| Some(exit.at));
    let known = known.unwrap_or(now);
    if now.saturating_sub(known) > OLD {
        let _ = forget(files);
        return None;
    }
    let state = if record.exit.is_some() {
        State::Ended
    } else if orphaned(&record, boot) {
        State::Orphaned
    } else {
        State::Lost
    };
    Some(made(state, Some(record)))
}

fn answer(files: &Files, id: HeldId, until: Instant) -> State {
    match ask(files, id, until) {
        Some(SessionState::Waiting) => State::Waiting,
        Some(SessionState::Running) => State::Running,
        Some(SessionState::Exited) => State::Exited,
        None => State::Unreachable,
    }
}

/// Whether the program of a dead holder ignored the end of its terminal.
fn orphaned(record: &Record, boot: &str) -> bool {
    left_program(record, boot).is_some()
}

/// That program, if it runs. It leads a session of its own.
fn left_program(record: &Record, boot: &str) -> Option<Pid> {
    let number = record.pid?;
    let pid = Pid::from_raw(i32::try_from(number).ok()?);
    let there = pid.as_raw() > 1
        && place::same_boot(&record.boot, boot)
        && leads(pid)
        && sys::is_same(number, record.pid_start);
    there.then_some(pid)
}

/// Whether it runs and leads a session.
fn leads(pid: Pid) -> bool {
    nix::unistd::getsid(Some(pid)) == Ok(pid) && alive(pid)
}

fn alive(pid: Pid) -> bool {
    nix::sys::signal::kill(pid, None).is_ok() && !zombie(pid)
}

/// Whether it ended and nobody has collected it, as in a container whose
/// first process is not an init.
fn zombie(pid: Pid) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        // The name before the state may hold any character.
        .is_ok_and(|stat| {
            stat.rsplit(") ")
                .next()
                .is_some_and(|rest| rest.starts_with('Z'))
        })
}

/// The lock of a holder that is gone, `None` when one lives. A list has it for
/// a moment while it looks, which is waited for up to `time`.
fn lock_of_dead(files: &Files, time: Duration) -> io::Result<Option<Lock>> {
    let mut lock = None;
    within(time, || {
        lock = files.try_lock()?;
        Ok(lock.is_some() || files.listens())
    })?;
    Ok(lock)
}

/// Removes what a dead holder left.
fn forget(files: &Files) -> io::Result<()> {
    let busy = || io::Error::new(io::ErrorKind::ResourceBusy, "this session still runs");
    let lock = lock_of_dead(files, MOMENT)?.ok_or_else(busy)?;
    if files.listens() {
        return Err(busy());
    }
    files.remove(lock, false);
    Ok(())
}

/// Asks a holder for its state, which needs no secret.
fn ask(files: &Files, id: HeldId, until: Instant) -> Option<SessionState> {
    let mut stream = place::dial(&files.socket()).ok()?;
    if !sys::peer_uid(&stream).is_ok_and(|uid| uid == sys::euid()) {
        return None;
    }
    let mut nonce = Nonce::default();
    sys::random(&mut nonce).ok()?;
    let hello = Frame::Hello(Hello {
        versions: VERSIONS,
        features: Vec::new(),
        nonce,
    });
    let mut request = hello.encode();
    request.extend_from_slice(&Frame::InfoRequest.encode());
    stream.write_all(&request).ok()?;
    let mut frames = Decoder::default();
    let mut buffer = [0; 4096];
    loop {
        while let Some(frame) = frames.next_frame().ok()? {
            if let Frame::Info(info) = frame {
                return (info.session == id).then_some(info.state);
            }
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return None;
        }
        let mut fds = [PollFd::new(
            std::os::fd::AsFd::as_fd(&stream),
            PollFlags::POLLIN,
        )];
        let timeout = PollTimeout::try_from(left.as_millis() + 1).unwrap_or(PollTimeout::MAX);
        let _ = poll(&mut fds, timeout);
        match stream.read(&mut buffer) {
            Ok(0) => return None,
            Ok(n) => frames.push(&buffer[..n]),
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => return None,
        }
    }
}

/// Prints one JSON object per line. The first names the folder and whether it
/// is there: a session missing from another one says nothing about it.
/// `{"more":true}` ends a list that leaves some out.
pub(crate) fn list(folder: &Path) -> io::Result<()> {
    let missing = !folder.try_exists()?;
    let (entries, more) = entries(folder)?;
    let mut out = io::BufWriter::new(io::stdout().lock());
    let place = Place {
        folder: folder.to_string_lossy().into_owned(),
        missing,
    };
    writeln!(out, "{}", serde_json::to_string(&place)?)?;
    for entry in entries {
        writeln!(out, "{}", serde_json::to_string(&entry)?)?;
    }
    if more {
        writeln!(out, "{{\"more\":true}}")?;
    }
    out.flush()
}

/// Removes the record of a session that is over, once the app has it.
pub(crate) fn drop_record(folder: &Path, id: HeldId) -> io::Result<()> {
    check(folder)?;
    forget(&Files::new(folder, id))
}

/// Ends a session without its secret, as its owner can. A holder that does
/// not react is killed, and then what its program left running. Fails unless
/// both are gone.
pub(crate) fn stop(folder: &Path, id: HeldId) -> io::Result<()> {
    check(folder)?;
    let files = Files::new(folder, id);
    let none = || io::Error::new(io::ErrorKind::NotFound, "no holder runs");
    let record = files.known().record();
    // A holder has no record before its program runs, and the program can
    // write to this folder: the socket knows better.
    let listener = place::dial(&files.socket())
        .and_then(|stream| sys::peer_pid(&stream))
        .ok();
    // Someone else may have the lock for a moment, and the holder's number.
    let recorded = || {
        let record = record.as_ref()?;
        let same = place::same_boot(&record.boot, &place::boot())
            && sys::is_same(record.holder, record.holder_start);
        same.then(|| i32::try_from(record.holder).ok())?
    };
    let holder = listener.or_else(recorded).filter(|&pid| pid > 1);
    // While it has the lock, the number is its own. Without the file that
    // cannot be asked, and the socket gave the number just now.
    let runs = || -> io::Result<bool> {
        if files.lock().exists() {
            return Ok(files.try_lock()?.is_none());
        }
        Ok(listener.is_some_and(|pid| alive(Pid::from_raw(pid))))
    };
    if !runs()? {
        let left = record
            .as_ref()
            .is_some_and(|record| record.exit.is_none() && orphaned(record, &place::boot()));
        return if left { end_left(&files) } else { Err(none()) };
    }
    let holder = holder
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "its record is unreadable"))?;
    let late = || io::Error::new(io::ErrorKind::TimedOut, "it did not end");
    let ended = [Signal::SIGTERM, Signal::SIGKILL].into_iter().try_fold(
        false,
        |ended, signal| -> io::Result<bool> {
            if ended {
                return Ok(true);
            }
            match nix::sys::signal::kill(Pid::from_raw(holder), signal) {
                Ok(()) | Err(nix::Error::ESRCH) => {}
                Err(error) => return Err(error.into()),
            }
            within(Duration::from_secs(5), || Ok(!runs()?))
        },
    )?;
    if !ended {
        return Err(late());
    }
    end_left(&files)
}

/// Ends what the program of a dead holder left running.
fn end_left(files: &Files) -> io::Result<()> {
    // Written since, when its program started meanwhile.
    let Some(record) = files.known().record() else {
        return Ok(());
    };
    let boot = place::boot();
    let left = || {
        let runs = record.exit.is_none();
        runs.then(|| left_program(&record, &boot)).flatten()
    };
    let Some(pid) = left() else { return Ok(()) };
    let over = || Ok(!leads(pid));
    if within(Duration::from_secs(1), over)? {
        return Ok(());
    }
    // Another process may have the number by now.
    if left() != Some(pid) {
        return Ok(());
    }
    let _ = nix::sys::signal::killpg(pid, Signal::SIGKILL);
    within(Duration::from_secs(1), over)?
        .then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "its program did not end"))
}

/// Whether `done` became true in `time`.
fn within(time: Duration, mut done: impl FnMut() -> io::Result<bool>) -> io::Result<bool> {
    let until = Instant::now() + time;
    loop {
        if done()? {
            return Ok(true);
        }
        if Instant::now() >= until {
            return Ok(false);
        }
        #[expect(clippy::disallowed_methods, reason = "no async runtime in the helper")]
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Joins standard input and output to a holder, for a connection that cannot
/// reach its socket. Ends when either side does.
pub(crate) fn connect(folder: &Path, id: HeldId) -> io::Result<()> {
    check(folder)?;
    let stream = place::dial(&Files::new(folder, id).socket())?;
    stream.set_nonblocking(false)?;
    if sys::peer_uid(&stream)? != sys::euid() {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut up = stream.try_clone()?;
    std::thread::spawn(move || {
        let _ = pump(&mut io::stdin().lock(), &mut up);
        // The holder sees the end, closes, and the other way ends.
        let _ = up.shutdown(std::net::Shutdown::Write);
    });
    pump(&mut &stream, &mut io::stdout().lock())
}

/// Copies until the end, and passes on every part at once.
fn pump(from: &mut impl Read, to: &mut impl Write) -> io::Result<()> {
    let mut buffer = vec![0; 64 * 1024];
    loop {
        match from.read(&mut buffer) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                to.write_all(&buffer[..n])?;
                to.flush()?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::testdir::TestDir;

    /// What a holder that was killed left of `id`.
    fn dead(folder: &Path, id: HeldId) -> Files {
        let files = Files::new(folder, id);
        let record = Record {
            holder: 7,
            pid: None,
            holder_start: None,
            pid_start: None,
            started: 1,
            boot: place::boot(),
            version: "1".into(),
            full_access: false,
            exit: None,
            stopped: false,
            fault: None,
            lost: None,
        };
        files.note_record(&record).unwrap();
        drop(files.try_lock().unwrap());
        files
    }

    /// Longer than any machine needs.
    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn a_list_that_looks_does_not_make_a_dead_session_a_living_one() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        let files = dead(&folder, id);
        let lock = files.try_lock().unwrap().unwrap();
        let (boot, until) = (place::boot(), Instant::now() + LONG);
        let (listed, taken) = std::thread::scope(|scope| {
            let lists = scope.spawn(|| entry(&files, id, &boot, until).unwrap().state);
            let forgets = scope.spawn(|| lock_of_dead(&files, LONG).unwrap().is_some());
            #[expect(clippy::disallowed_methods, reason = "no async runtime in the helper")]
            std::thread::sleep(Duration::from_millis(100));
            drop(lock);
            (lists.join().unwrap(), forgets.join().unwrap())
        });
        assert_eq!((listed, taken), (State::Lost, true));
    }

    #[test]
    fn a_session_forgotten_right_after_a_list_looked_does_not_come_back() {
        struct Over<'a>(&'a AtomicBool);
        impl Drop for Over<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !over.load(Ordering::Relaxed) {
                    entries(&folder).unwrap();
                }
            });
            let _over = Over(&over);
            for n in 0..=255 {
                let id = HeldId::from_bytes([n; 16]);
                let files = dead(&folder, id);
                // The list removes the lock file when it lets go.
                let until = Instant::now() + LONG;
                while files.lock().exists() {
                    assert!(Instant::now() < until, "the list looks");
                }
                drop_record(&folder, id).unwrap();
            }
        });
        assert_eq!(entries(&folder).unwrap().0.len(), 0);
    }
}

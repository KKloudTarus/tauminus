// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the folder of holders says: which sessions live, which ended, and
//! which were lost. Reading it is also when files of dead holders go.

use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(unix)]
use nix::sys::signal::Signal;
#[cfg(unix)]
use nix::unistd::Pid;
use serde::Serialize;
use tauminus_domain::hold::{Decoder, Frame, HeldId, Hello, Nonce, SessionState, VERSIONS};

use super::os::{self, AsSource as _, Entry as Wait};
use super::place::{self, Files, Known, Record};
use crate::sys;

/// How long a holder may take to answer. It never blocks, so a slower one is
/// stopped or the machine is overloaded.
const ANSWER: Duration = Duration::from_secs(1);
/// How long a record nobody asked for stays, after its end was known.
const OLD: u64 = 30 * 24 * 60 * 60 * 1000;
/// Short lists include older records up to this size.
const MOST: usize = 512;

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
    let unreachable = || Some(made(State::Unreachable, files.known().record()));
    let lock = if files.lock().exists() {
        match files.try_lock() {
            Ok(Some(lock)) => Some(lock),
            Ok(None) => return Some(made(answer(files, id, until), files.known().record())),
            Err(_) => return unreachable(),
        }
    } else {
        None
    };
    // Its lock file may have been removed while it runs.
    if files.listens() {
        return Some(made(answer(files, id, until), files.known().record()));
    }
    if let Some(lock) = lock {
        files.remove(lock, true);
    }
    let mut record = match files.known() {
        // Its program never ran.
        Known::Nothing => return None,
        Known::Broken => return Some(made(State::Lost, None)),
        Known::Record(record) => *record,
    };
    let now = place::now_ms();
    let known = match (record.exit, record.lost) {
        (Some(exit), _) => exit.at,
        (None, Some(lost)) => lost,
        (None, None) => {
            record.lost = Some(now);
            // Tried again by the next list.
            let _ = files.write_record(&record);
            now
        }
    };
    // A same-boot lost program may still run. Only display confirmation or
    // an explicit close may dismiss its unread warning, regardless of age.
    let may_still_run = record.exit.is_none() && place::same_boot(&record.boot, boot);
    if !may_still_run && now.saturating_sub(known) > OLD {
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
fn left_program(record: &Record, boot: &str) -> Option<i32> {
    let number = record.pid?;
    let pid = i32::try_from(number).ok()?;
    let there = pid > 1
        && place::same_boot(&record.boot, boot)
        && leads(pid)
        && sys::is_same(number, record.pid_start);
    there.then_some(pid)
}

/// Whether it runs and leads a session.
#[cfg(unix)]
fn leads(pid: i32) -> bool {
    let pid = Pid::from_raw(pid);
    nix::unistd::getsid(Some(pid)) == Ok(pid) && alive(pid.as_raw())
}

/// Whether it runs. A program of a holder has no session of its own on
/// Windows; its start time tells it apart.
#[cfg(windows)]
fn leads(pid: i32) -> bool {
    alive(pid)
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    let pid = Pid::from_raw(pid);
    nix::sys::signal::kill(pid, None).is_ok() && !zombie(pid)
}

#[cfg(windows)]
fn alive(pid: i32) -> bool {
    u32::try_from(pid)
        .ok()
        .and_then(|pid| crate::winsys::Process::open(pid, false).ok())
        .is_some_and(|process| process.running())
}

/// Asks the holder `pid` to end, and on the second step makes it.
#[cfg(unix)]
fn end_holder(pid: i32, firmly: bool) -> io::Result<()> {
    let signal = if firmly {
        Signal::SIGKILL
    } else {
        Signal::SIGTERM
    };
    match nix::sys::signal::kill(Pid::from_raw(pid), signal) {
        Ok(()) | Err(nix::Error::ESRCH) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// The holder a stop ends, by one handle kept through every step: while it
/// is open, Windows gives its number to no other process. Its event is
/// named by it, and only it is ended.
#[cfg(windows)]
struct Holder {
    pid: u32,
    start: u64,
    process: crate::winsys::Process,
}

#[cfg(windows)]
impl Holder {
    /// The process `pid` if it runs and, when `start` is known, started then.
    /// `None` when it is not there, or another process has its number.
    fn open(pid: u32, start: Option<u64>) -> io::Result<Option<Self>> {
        let process = match crate::winsys::Process::open(pid, true) {
            Ok(process) => process,
            // It is gone.
            Err(error) if error.raw_os_error() == Some(87) => return Ok(None),
            Err(error) => return Err(error),
        };
        let started = process.started()?;
        if !process.running() || start.is_some_and(|start| start != started) {
            return Ok(None);
        }
        Ok(Some(Self {
            pid,
            start: started,
            process,
        }))
    }

    /// Asks it to end, and on the second step makes it. One that cannot be
    /// asked is made to at once.
    fn end(&self, firmly: bool) -> io::Result<()> {
        if !self.process.running() {
            return Ok(());
        }
        if !firmly {
            let name = super::signals::stop_event_of(self.pid, self.start);
            if let Ok(stop) = crate::winsys::Event::open(&name) {
                return stop.set();
            }
        }
        match self.process.terminate(1) {
            // It ended meanwhile.
            Err(_) if !self.process.running() => Ok(()),
            done => done,
        }
    }
}

/// `target` if it is the holder, with no start to check it by: then its
/// number came from the socket, and it may have ended before it was opened
/// and its number gone to another process. With its handle open the number
/// is its own, so the socket, asked again, must still give it.
#[cfg(windows)]
fn confirmed(
    target: Option<Holder>,
    noted: Option<u64>,
    listening: impl FnOnce() -> Option<u32>,
) -> Option<Holder> {
    let target = target?;
    (noted.is_some() || listening() == Some(target.pid)).then_some(target)
}

/// Ends the program a holder left, and what it started, if it is still the
/// one that started at `start`.
#[cfg(unix)]
fn end_program(pid: i32, _start: Option<u64>) {
    let _ = nix::sys::signal::killpg(Pid::from_raw(pid), Signal::SIGKILL);
}

/// Checks it on the handle that ends it, so the number cannot pass to
/// another process between the two.
#[cfg(windows)]
fn end_program(pid: i32, start: Option<u64>) {
    let Some(process) = u32::try_from(pid)
        .ok()
        .and_then(|pid| crate::winsys::Process::open(pid, true).ok())
    else {
        return;
    };
    if process.running() && start.is_some() && process.started().ok() == start {
        let _ = process.terminate(1);
    }
}

/// Whether it ended and nobody has collected it, as in a container whose
/// first process is not an init.
#[cfg(unix)]
fn zombie(pid: Pid) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        // The name before the state may hold any character.
        .is_ok_and(|stat| {
            stat.rsplit(") ")
                .next()
                .is_some_and(|rest| rest.starts_with('Z'))
        })
}

/// Removes what a dead holder left.
fn forget(files: &Files) -> io::Result<()> {
    let busy = || io::Error::new(io::ErrorKind::ResourceBusy, "this session still runs");
    let lock = files.try_lock()?.ok_or_else(busy)?;
    if files.listens() {
        return Err(busy());
    }
    files.remove_record()?;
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
        let mut one = [Wait::new(stream.source(), true, false)];
        let _ = os::wait(&mut one, Some(left + Duration::from_millis(1)));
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
        Ok(listener.is_some_and(alive))
    };
    if !runs()? {
        let left = record
            .as_ref()
            .is_some_and(|record| record.exit.is_none() && orphaned(record, &place::boot()));
        return match record.filter(|_| left) {
            Some(record) => end_left(&files, (record.holder, record.holder_start)),
            None => Err(none()),
        };
    }
    let holder = holder
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "its record is unreadable"))?;
    let late = || io::Error::new(io::ErrorKind::TimedOut, "it did not end");
    let number = holder.cast_unsigned();
    // Noted while it runs, so that its successor is not taken for it.
    #[cfg(unix)]
    let (stopped, end) = ((number, sys::noted_start(number)), |firmly| {
        end_holder(holder, firmly)
    });
    #[cfg(windows)]
    let (stopped, end) = {
        // The record knows when its holder started; another process with
        // its number now is not it.
        let noted = record
            .as_ref()
            .filter(|record| record.holder == number)
            .and_then(|record| record.holder_start);
        let listening = || {
            let stream = place::dial(&files.socket()).ok()?;
            sys::peer_pid(&stream).ok().map(i32::cast_unsigned)
        };
        let target = confirmed(Holder::open(number, noted)?, noted, listening);
        let stopped = (number, target.as_ref().map(|target| target.start).or(noted));
        let end = move |firmly| target.as_ref().map_or(Ok(()), |target| target.end(firmly));
        (stopped, end)
    };
    let ended = [false, true]
        .into_iter()
        .try_fold(false, |ended, firmly| -> io::Result<bool> {
            if ended {
                return Ok(true);
            }
            end(firmly)?;
            within(Duration::from_secs(5), || Ok(!runs()?))
        })?;
    if !ended {
        return Err(late());
    }
    end_left(&files, stopped)
}

/// Ends what the program of the dead holder `stopped`, its number and noted
/// start, left running. The record is read again, as its program may have
/// started meanwhile; one that another holder wrote since, which may have
/// taken the session's name by now, is left alone.
fn end_left(files: &Files, stopped: (u32, Option<u64>)) -> io::Result<()> {
    let Some(record) = files.known().record() else {
        return Ok(());
    };
    if !same_holder(&record, stopped) {
        return Ok(());
    }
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
    end_program(pid, record.pid_start);
    within(Duration::from_secs(1), over)?
        .then_some(())
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "its program did not end"))
}

/// Whether `record` is that of the holder `stopped`. On Unix a holder keeps
/// its number when it becomes another release, and its noted start may
/// change with it; on Windows it can do neither.
fn same_holder(record: &Record, (holder, start): (u32, Option<u64>)) -> bool {
    record.holder == holder && (cfg!(unix) || (start.is_some() && record.holder_start == start))
}

/// Whether `done` became true in `time`.
fn within(time: Duration, done: impl Fn() -> io::Result<bool>) -> io::Result<bool> {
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
    use super::*;

    fn written_by(holder: u32, holder_start: Option<u64>) -> Record {
        Record {
            holder,
            pid: Some(9),
            holder_start,
            pid_start: Some(1),
            started: 1,
            boot: place::boot(),
            version: "1".into(),
            full_access: false,
            exit: None,
            stopped: false,
            fault: None,
            lost: None,
        }
    }

    #[test]
    fn what_a_stopped_holder_left_is_told_from_its_successors() {
        let stopped = (7, Some(100));
        assert!(same_holder(&written_by(7, Some(100)), stopped));
        // Another holder took the session's name.
        assert!(!same_holder(&written_by(8, Some(100)), stopped));
        // On Windows the number alone may be another process's by now.
        assert_eq!(same_holder(&written_by(7, Some(101)), stopped), cfg!(unix));
        assert_eq!(same_holder(&written_by(7, None), (7, None)), cfg!(unix));
    }

    /// A process that waits, with the stop event a holder of its number and
    /// start would have. It starts nothing, so ending it leaves nothing.
    #[cfg(windows)]
    fn waiting() -> (std::process::Child, u64, crate::winsys::Event) {
        let child = std::process::Command::new("ping.exe")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let start = crate::winsys::Process::open(child.id(), false)
            .unwrap()
            .started()
            .unwrap();
        let name = super::super::signals::stop_event_of(child.id(), start);
        (child, start, crate::winsys::Event::create(&name).unwrap())
    }

    #[cfg(windows)]
    #[test]
    fn a_stop_reaches_only_the_holder_that_was_found() {
        // The record says it started at another time: another process has
        // its number now, and is neither asked nor ended.
        let (mut other, start, asked) = waiting();
        assert!(Holder::open(other.id(), Some(start - 1)).unwrap().is_none());
        assert!(!asked.is_set());
        assert!(other.try_wait().unwrap().is_none());

        // Found, then gone before each step: nothing else is reached.
        let (mut found, _, _) = waiting();
        let holder = Holder::open(found.id(), None).unwrap().unwrap();
        found.kill().unwrap();
        found.wait().unwrap();
        for firmly in [false, true] {
            holder.end(firmly).unwrap();
        }
        assert!(!asked.is_set());
        assert!(other.try_wait().unwrap().is_none());

        // The one found is asked first, then ended.
        let holder = Holder::open(other.id(), Some(start)).unwrap().unwrap();
        holder.end(false).unwrap();
        assert!(asked.is_set());
        assert!(other.try_wait().unwrap().is_none());
        drop(asked);
        holder.end(true).unwrap();
        let ended = other.wait().unwrap();
        assert_eq!(ended.code(), Some(1));
    }

    /// A holder known only by the number the socket gave is stopped only if
    /// the socket still gives it once its handle is open. One with a noted
    /// start needs no more.
    #[cfg(windows)]
    #[test]
    fn a_holder_without_a_record_is_confirmed_by_its_socket() {
        let (mut other, start, asked) = waiting();
        let pid = other.id();
        let open = || Holder::open(pid, None).unwrap();
        // It ended and its number went to `other`: someone else listens now,
        // or nobody does.
        for listening in [Some(pid + 4), None] {
            let target = confirmed(open(), None, || listening);
            assert!(target.is_none(), "{listening:?}");
        }
        assert!(!asked.is_set());
        assert!(other.try_wait().unwrap().is_none());
        // Its record says when it started: the socket is not asked.
        let target = confirmed(Holder::open(pid, Some(start)).unwrap(), Some(start), || {
            unreachable!("asked")
        });
        assert!(target.is_some());
        // It still listens: it is stopped.
        let target = confirmed(open(), None, || Some(pid)).unwrap();
        target.end(false).unwrap();
        assert!(asked.is_set());
        drop(asked);
        target.end(true).unwrap();
        assert_eq!(other.wait().unwrap().code(), Some(1));
    }

    /// A program a dead holder left is ended only while it is the one that
    /// started then: a process that got its number since is left alone, and
    /// so is one whose start nobody noted.
    #[cfg(windows)]
    #[test]
    fn what_a_dead_holder_left_is_told_from_a_successor() {
        let (mut other, start, _) = waiting();
        let pid = i32::try_from(other.id()).unwrap();
        // Ending takes a moment: it is watched for a while.
        let watched = crate::winsys::Process::open(other.id(), false).unwrap();
        let ends = || within(Duration::from_millis(500), || Ok(!watched.running())).unwrap();
        for noted in [Some(start - 1), Some(start + 1), None] {
            end_program(pid, noted);
            assert!(!ends(), "{noted:?}");
        }
        end_program(pid, Some(start));
        assert!(ends());
        assert_eq!(other.wait().unwrap().code(), Some(1));
    }
}

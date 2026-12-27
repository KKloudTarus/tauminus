// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the folder of holders says: which sessions live, which ended, and
//! which were lost. Reading it is also when files of dead holders go.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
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
/// How long a process that ends may still be there after it let go of its lock.
const GOING: Duration = Duration::from_millis(100);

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
    /// The holder is gone, and its program goes on without a terminal, or may
    /// do so: then no process is named.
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
    let there = files.lock().exists();
    // A start that was refused takes the lock file of a dead holder with it.
    // Without a time in the record, that session would never get old.
    let undated = |known: Known| known.record().is_some_and(|record| record.undated());
    if there || (undated(files.known()) && !files.listens()) {
        let mut state = State::Unreachable;
        let looked = within(until.saturating_duration_since(Instant::now()), || {
            lock = files.try_lock()?;
            // Nobody answers either while another list looks at a dead
            // holder. That one has the lock only for a moment.
            if lock.is_none() {
                state = answer(files, id, until);
            }
            Ok(lock.is_some() || state != State::Unreachable)
        });
        // Where no lock file can be made, nobody has the lock.
        if lock.is_none() && (there || looked.is_ok()) {
            return Some(made(state, files.known().record()));
        }
    }
    // Its lock file may have been removed while it runs.
    if files.listens() {
        if let Some(lock) = lock {
            files.remove_lock(lock);
        }
        return Some(made(answer(files, id, until), files.known().record()));
    }
    // One that is stopped may take no more connections. Its files stay.
    let record = files.known().record();
    if record.as_ref().is_some_and(|record| stays(record, boot)) {
        if let Some(lock) = lock {
            files.remove_lock(lock);
        }
        return Some(made(State::Unreachable, record));
    }
    // It may have ended just now, and noted how its program did.
    let mut known = files.known();
    let now = place::now_ms();
    if let Some(lock) = lock {
        let mut noted = true;
        if let Known::Record(record) = &mut known
            && record.undated()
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
    let mut record = match known {
        // Its program never ran.
        Known::Nothing => return None,
        Known::Broken if files.is_old() => {
            let age = files.written().and_then(|at| at.elapsed().ok());
            let old = age.is_some_and(|age| age > Duration::from_millis(OLD));
            if old && forget(files, false).is_ok() {
                return None;
            }
            return Some(Entry {
                restarted: true,
                ..made(State::Lost, None)
            });
        }
        Known::Broken => return Some(made(State::Orphaned, None)),
        Known::Record(record) => *record,
    };
    let known = record.exit.map_or(record.lost, |exit| Some(exit.at));
    let known = known.unwrap_or(now);
    // One whose program goes on is refused.
    if now.saturating_sub(known) > OLD && forget(files, false).is_ok() {
        return None;
    }
    let state = if record.exit.is_some() {
        State::Ended
    } else if let Some(program) = left_program(&record, boot) {
        // Someone may end the process that is named here.
        record.pid = record.pid.filter(|_| program.started.is_some());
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

/// Whether the process that wrote the record still runs.
fn holds(record: &Record, boot: &str) -> bool {
    place::same_boot(&record.boot, boot) && runs(record)
}

/// A process, and when the system says it started: a number is used again.
#[derive(Debug, Clone, Copy)]
struct Process {
    pid: Pid,
    /// `None` when nobody could tell.
    started: Option<u64>,
}

impl Process {
    /// The one that has the number now, unless it is known to be another than
    /// the one whose start was noted. Nobody can tell when that failed either.
    fn noted(number: u32, start: Option<u64>) -> Option<Self> {
        let pid = Pid::from_raw(i32::try_from(number).ok()?);
        if pid.as_raw() <= 1 || !exists(pid) {
            return None;
        }
        let starts = sys::started(number).zip(start);
        let started = starts.map(|(started, _)| started);
        starts
            .is_none_or(|(started, noted)| sys::is_noted(started, noted))
            .then_some(Self { pid, started })
    }

    /// The one that listens for a session.
    fn listener(files: &Files) -> Option<Self> {
        let mut stream = place::dial(&files.socket()).ok()?;
        let pid = peer(&stream)?;
        let started = sys::started(pid.as_raw().unsigned_abs());
        // It says nothing before it is asked. If it hung up, it may have ended
        // before its start was looked for.
        let waits = stream.read(&mut [0]);
        let there = waits.is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock);
        let started = started.filter(|_| there);
        Some(Self { pid, started })
    }

    /// Whether it wrote the record.
    fn wrote(&self, record: &Record, boot: &str) -> bool {
        let starts = self.started.zip(record.holder_start);
        u32::try_from(self.pid.as_raw()) == Ok(record.holder)
            && place::same_boot(&record.boot, boot)
            && starts.is_none_or(|(started, noted)| sys::is_noted(started, noted))
    }
}

/// Who listens at the other end.
fn peer(stream: &UnixStream) -> Option<Pid> {
    let pid = sys::peer_pid(stream).ok()?;
    (pid > 1).then(|| Pid::from_raw(pid))
}

/// Whether a process has the number of the one that wrote the record, unless it
/// is known to be another. After a restart of the machine it may be one.
fn runs(record: &Record) -> bool {
    recorded(record).is_some()
}

/// That process. A holder runs as the owner of its files, so it is none of
/// another user's.
fn recorded(record: &Record) -> Option<Process> {
    let holder = Process::noted(record.holder, record.holder_start)?;
    alive(holder.pid).then_some(holder)
}

/// The same for one that seems to have let go of its lock: it may be ending.
fn stays(record: &Record, boot: &str) -> bool {
    !within(GOING, || Ok(!holds(record, boot))).unwrap_or(false)
}

/// The program of a dead holder, if it ignored the end of its terminal and
/// still runs. It leads a session of its own.
fn left_program(record: &Record, boot: &str) -> Option<Process> {
    let number = record.program()?;
    let there = place::same_boot(&record.boot, boot);
    let program = there.then(|| Process::noted(number, record.pid_start))??;
    leads(program.pid).then_some(program)
}

/// Whether it runs and leads a session.
fn leads(pid: Pid) -> bool {
    nix::unistd::getsid(Some(pid)) == Ok(pid) && exists(pid)
}

/// Whether it runs, and as this user.
fn alive(pid: Pid) -> bool {
    nix::sys::signal::kill(pid, None).is_ok() && !zombie(pid)
}

/// Whether it runs, also as another user: `sudo` may have taken the place of
/// the shell.
fn exists(pid: Pid) -> bool {
    let there = nix::sys::signal::kill(pid, None);
    matches!(there, Ok(()) | Err(nix::Error::EPERM)) && !zombie(pid)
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

/// What the file says once its holder is gone, `None` while that `lives`. One
/// without its lock file may note its program, and end, between the look at the
/// file and the one at the holder.
fn last_known(read: impl Fn() -> Known, lives: impl Fn(&Known) -> bool) -> Option<Known> {
    let mut known = read();
    while !lives(&known) {
        let now = read();
        if now == known {
            return Some(known);
        }
        known = now;
    }
    None
}

/// Removes what a dead holder left. Only that tells of a program that goes on,
/// so then it stays, unless the user was `told`. A stop may still look for it.
fn forget(files: &Files, told: bool) -> io::Result<()> {
    let busy = |why| io::Error::new(io::ErrorKind::ResourceBusy, why);
    let runs_still = || busy("this session still runs");
    let lock = lock_of_dead(files, MOMENT)?.ok_or_else(runs_still)?;
    let lives = |known: &Known| {
        // Which boot this is takes another program on macOS, so that comes last.
        let holds = |record: &Record| runs(record) && stays(record, &place::boot());
        files.listens() || matches!(known, Known::Record(record) if holds(record))
    };
    let refused = match last_known(|| files.known(), lives) {
        None => Some(runs_still()),
        Some(known) => {
            let goes_on = match &known {
                Known::Nothing => false,
                Known::Broken => !files.is_old(),
                Known::Record(record) => {
                    record.program().is_some() && left_program(record, &place::boot()).is_some()
                }
            };
            (goes_on && !told).then(|| busy("its program may still run"))
        }
    };
    let Some(refused) = refused else {
        files.remove(lock, false);
        return Ok(());
    };
    files.remove_lock(lock);
    Err(refused)
}

/// Writes into the record why this process, the holder of the session, failed.
/// It has let go of its place by then, so the session may be forgotten already
/// and its name taken again.
pub(super) fn note_fault(files: &Files, fault: Option<String>) {
    let Ok(Some(lock)) = lock_of_dead(files, MOMENT) else {
        return;
    };
    match files.known() {
        Known::Record(mut record) if record.holder == std::process::id() => {
            record.fault = fault;
            // Not waiting for the disk: who forgets the session waits for the
            // lock.
            let _ = files.note_record(&record);
        }
        // The lock file is only this attempt's.
        Known::Nothing => files.remove(lock, true),
        Known::Record(_) | Known::Broken => {}
    }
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

/// Removes the record of a session that is over, once the app has it. `told`:
/// the user knows that its program may go on.
pub(crate) fn drop_record(folder: &Path, id: HeldId, told: bool) -> io::Result<()> {
    check(folder)?;
    forget(&Files::new(folder, id), told)
}

/// Ends a session without its secret, as its owner can. A holder that does
/// not react is killed, and then what its program left running. `false` when
/// nothing of it ran. Fails unless nothing does afterwards, also where nobody
/// can tell.
pub(crate) fn stop(folder: &Path, id: HeldId) -> io::Result<bool> {
    check(folder)?;
    let boot = place::boot();
    let (held, record) = end_holder(&Files::new(folder, id), &boot)?;
    let left = || left_program(record.as_ref()?, &boot);
    let ran = held || left().is_some();
    end_left(left)?;
    Ok(ran)
}

/// Ends the holder of a session. Returns whether there was one, and the last
/// that it wrote down, which may be forgotten by now, and the session's name
/// taken by another holder.
fn end_holder(files: &Files, boot: &str) -> io::Result<(bool, Option<Record>)> {
    let record = files.known().record();
    // A holder has no record before its program runs, and the program can
    // write to this folder: the socket knows better.
    let noted = || {
        let record = record.as_ref()?;
        place::same_boot(&record.boot, boot).then(|| recorded(record))?
    };
    let holder = Process::listener(files).or_else(noted);
    let held = || -> io::Result<bool> { Ok(files.lock().exists() && files.try_lock()?.is_none()) };
    // Its lock file may have been removed, and made again by someone else. A
    // list that looks has the lock for a moment.
    let there = holder.is_some_and(|holder| alive(holder.pid));
    if !there && within(MOMENT, || Ok(!held()?))? {
        // It may have written since the first look.
        return Ok((false, last_word(files, record, |_| true)?));
    }
    let holder = holder.ok_or_else(unreadable)?;
    let last = RefCell::new(record.filter(|record| holder.wrote(record, boot)));
    // Its program may start meanwhile.
    let look = || {
        let record = files.known().record();
        if let Some(record) = record.filter(|record| holder.wrote(record, boot)) {
            last.replace(Some(record));
        }
    };
    let ended = end(
        holder,
        || sys::started(holder.pid.as_raw().unsigned_abs()),
        || {
            look();
            held()
        },
        || place::dial(&files.socket()).is_ok_and(|stream| peer(&stream) == Some(holder.pid)),
        Duration::from_secs(5),
    )?;
    if !ended {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "it did not end"));
    }
    let its = |record: &Record| holder.wrote(record, boot);
    Ok((true, last_word(files, last.into_inner(), its)?))
}

fn unreadable() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "its record is unreadable")
}

/// The record that a holder, which is gone, left: the one that is there if it
/// is `its`, or the `last` that was seen. `None` when its program never ran.
fn last_word(
    files: &Files,
    last: Option<Record>,
    its: impl Fn(&Record) -> bool,
) -> io::Result<Option<Record>> {
    let known = files.known();
    let broken = known == Known::Broken && !files.is_old();
    if let Some(record) = known.record().filter(its) {
        return Ok(Some(record));
    }
    match last {
        // It noted its program right before that runs, and nobody saw that.
        Some(last) if last.pid.is_none() && last.exit.is_none() => {
            let reason = "its record is gone, and nobody can tell what it ran";
            Err(io::Error::new(io::ErrorKind::InvalidData, reason))
        }
        None if broken => Err(unreadable()),
        last => Ok(last),
    }
}

/// Asks a holder to end and kills one that did not after `time`. Returns
/// whether it is gone. Another process can get its number as soon as it is, so
/// the start is compared before each signal: `started` says the one of the
/// process that has the number now. Where nobody can tell, `listens` says
/// whether that process answers for the session. `held` says whether someone
/// has the lock, who need not be the holder.
fn end(
    holder: Process,
    started: impl Fn() -> Option<u64>,
    held: impl Fn() -> io::Result<bool>,
    listens: impl Fn() -> bool,
    time: Duration,
) -> io::Result<bool> {
    let pid = holder.pid;
    let same = || Some(holder.started? == started()?);
    // With the lock taken it is most likely there, and the start is asked only
    // before a signal.
    let gone = || -> io::Result<bool> {
        let held = held()?;
        Ok(!alive(pid) || (!held && same() == Some(false)))
    };
    for signal in [Signal::SIGTERM, Signal::SIGKILL] {
        match same() {
            Some(true) => {}
            Some(false) => return Ok(true),
            None if listens() => {}
            None => return Ok(!alive(pid)),
        }
        match nix::sys::signal::kill(pid, signal) {
            Ok(()) | Err(nix::Error::ESRCH) => {}
            Err(error) => return Err(error.into()),
        }
        if within(time, gone)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Ends what the program of a dead holder left running: `left` says which
/// process that is now, if any.
fn end_left(left: impl Fn() -> Option<Process>) -> io::Result<()> {
    let Some(Process { pid, .. }) = left() else {
        return Ok(());
    };
    let over = || Ok(!leads(pid));
    if within(Duration::from_secs(1), over)? {
        return Ok(());
    }
    // Another process may have the number by now.
    let Some(program) = left() else {
        return Ok(());
    };
    // Not where nobody can tell.
    if program.started.is_some() {
        let _ = nix::sys::signal::killpg(pid, Signal::SIGKILL);
    }
    if within(Duration::from_secs(1), over)? || left().is_none() {
        return Ok(());
    }
    let reason = "its program did not end";
    Err(io::Error::new(io::ErrorKind::TimedOut, reason))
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
    use std::cell::Cell;
    use std::os::unix::net::UnixListener;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::testdir::TestDir;

    /// What a holder that was killed left of `id`.
    fn dead(folder: &Path, id: HeldId) -> Files {
        let files = Files::new(folder, id);
        files.note_record(&Record::of_this_process()).unwrap();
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

    /// Runs `race` while one dead session after another is forgotten, each as
    /// soon as it is `ready`.
    fn none_comes_back(race: impl Fn(&Files, HeldId) + Sync, ready: impl Fn(&Files), locked: bool) {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        for n in 0..=255 {
            let id = HeldId::from_bytes([n; 16]);
            let files = dead(&folder, id);
            if !locked {
                std::fs::remove_file(files.lock()).unwrap();
            }
            std::thread::scope(|scope| {
                scope.spawn(|| race(&files, id));
                ready(&files);
                drop_record(&folder, id, false).unwrap();
            });
            assert_eq!(files.known(), Known::Nothing, "session {n}");
        }
        assert_eq!(entries(&folder).unwrap().0.len(), 0);
    }

    #[test]
    fn a_session_forgotten_right_after_a_list_looked_does_not_come_back() {
        // The list removes the lock file when it lets go.
        let looked = |files: &Files| {
            let until = Instant::now() + LONG;
            while files.lock().exists() {
                assert!(Instant::now() < until, "the list looks");
            }
        };
        none_comes_back(|files, _| drop(entries(files.folder())), looked, true);
    }

    /// A list that finds no lock file has to make one before it writes.
    #[test]
    fn a_session_without_a_lock_file_does_not_come_back_from_a_list() {
        // Each time a little later, so some of them meet the list as it writes.
        let turn = Cell::new(0);
        let later = |files: &Files| {
            turn.set(turn.get() + 1);
            for _ in 0..turn.get() {
                files.known();
            }
        };
        let boot = place::boot();
        let list = |files: &Files, id| drop(entry(files, id, &boot, Instant::now() + LONG));
        none_comes_back(list, later, false);
    }

    #[test]
    fn a_session_forgotten_while_its_holder_fails_does_not_come_back() {
        let fails = |files: &Files, _| note_fault(files, Some("server.rs:1:1".into()));
        none_comes_back(fails, |_| {}, true);
    }

    #[test]
    fn a_failed_holder_says_where_only_in_its_own_record() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let fault = Some("server.rs:1:1".to_owned());
        let of = |n: u8, holder: u32| {
            let files = dead(&folder, HeldId::from_bytes([n; 16]));
            let mut record = files.known().record().unwrap();
            record.holder = holder;
            files.note_record(&record).unwrap();
            note_fault(&files, fault.clone());
            files.known().record().unwrap().fault
        };
        assert_eq!(of(1, std::process::id()), fault);
        // The name was free and another holder took it.
        assert_eq!(of(2, std::process::id() + 1), None);
        let gone = dead(&folder, HeldId::from_bytes([3; 16]));
        forget(&gone, false).unwrap();
        note_fault(&gone, fault.clone());
        assert_eq!(gone.known(), Known::Nothing);
        assert!(!gone.lock().exists());
        // The next list says the session is lost, and why.
        let (listed, _) = entries(&folder).unwrap();
        let listed = listed[0].record.as_ref().unwrap();
        assert!(listed.lost.is_some());
        assert_eq!(listed.fault, fault);
    }

    /// The files of a session whose holder, this process, runs without its lock
    /// file and answers nobody. It listens on what is returned.
    fn stopped(folder: &Path, id: HeldId) -> (Files, UnixListener) {
        let files = dead(folder, id);
        std::fs::remove_file(files.lock()).unwrap();
        let listener = UnixListener::bind(files.socket()).unwrap();
        let mut record = files.known().record().unwrap();
        record.holder_start = sys::noted_start(std::process::id());
        files.note_record(&record).unwrap();
        (files, listener)
    }

    /// Connects until the queue has room for `free` more. A full one refuses
    /// on macOS.
    fn fill(files: &Files, listener: &UnixListener, free: usize) {
        while place::dial(&files.socket()).is_ok() {}
        for _ in 0..free {
            listener.accept().unwrap();
        }
    }

    fn assert_unreachable(files: &Files, what: &str) {
        let record = files.known().record().unwrap();
        let (listed, _) = entries(files.folder()).unwrap();
        assert_eq!(listed[0].state, State::Unreachable, "{what}");
        assert!(files.socket().exists(), "{what}");
        assert_eq!(files.known().record().unwrap(), record, "{what}");
        assert!(
            !files.lock().exists(),
            "{what}: a stop would find no holder"
        );
    }

    #[test]
    fn a_list_leaves_the_files_of_a_holder_that_runs_without_its_lock_file() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let (files, listener) = stopped(&folder, HeldId::from_bytes([1; 16]));
        fill(&files, &listener, 1);
        assert_unreachable(&files, "its first connection takes the last place");
        assert_unreachable(&files, "the queue is full");
        // Someone made the lock file again.
        drop(files.try_lock().unwrap());
        assert_unreachable(&files, "the lock is free");
        // Linux does not refuse where a queue is full.
        drop(listener);
        drop(files.try_lock().unwrap());
        assert_unreachable(&files, "the lock is free, connections are refused");
        let mut record = files.known().record().unwrap();
        record.exit = Some(place::Ending {
            code: Some(0),
            signal: None,
            at: place::now_ms(),
        });
        files.note_record(&record).unwrap();
        drop(files.try_lock().unwrap());
        assert_unreachable(&files, "its program has ended, the lock is free");
        assert_unreachable(&files, "its program has ended");
        record.exit = None;
        files.note_record(&record).unwrap();
        assert_unreachable(&files, "no lock file, connections are refused");
    }

    #[test]
    fn a_session_whose_holder_runs_is_not_forgotten() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let (files, listener) = stopped(&folder, HeldId::from_bytes([1; 16]));
        let refused = |what: &str| {
            let error = forget(&files, false).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ResourceBusy, "{what}");
            assert!(files.socket().exists(), "{what}");
            assert!(files.known().record().is_some(), "{what}");
            assert!(
                !files.lock().exists(),
                "{what}: a stop would find no holder"
            );
        };
        fill(&files, &listener, 1);
        refused("it takes the last connection");
        drop(listener);
        refused("connections are refused");
        drop(files.try_lock().unwrap());
        refused("the lock is free");
    }

    /// On macOS a stopped holder whose queue is full refuses connections, so
    /// only its record says who it is. Nothing listens here: a program that
    /// another test starts could have a copy of the socket for a moment, and
    /// the stop would end this process.
    #[test]
    fn a_holder_that_refuses_connections_is_stopped() {
        for lock in [false, true] {
            let dir = TestDir::new();
            let folder = dir.path().join("hold");
            sys::create_private_dir(&folder).unwrap();
            let id = HeldId::from_bytes([1; 16]);
            let files = dead(&folder, id);
            let holder = sleeps();
            let mut record = files.known().record().unwrap();
            record.holder = holder.id();
            record.holder_start = sys::noted_start(holder.id());
            files.note_record(&record).unwrap();
            if !lock {
                std::fs::remove_file(files.lock()).unwrap();
            }
            assert!(beside(holder, || stop(&folder, id)).unwrap());
            assert!(!stop(&folder, id).unwrap(), "nothing is left");
        }
    }

    fn sleeps() -> Child {
        Command::new("/bin/sleep").arg("100").spawn().unwrap()
    }

    /// Does `work` while someone waits for the child, as its parent has to: one
    /// that ended still has its number until then. Leaves none behind.
    fn beside<T>(mut child: Child, work: impl FnOnce() -> T) -> T {
        struct Over<'a>(&'a AtomicBool);
        impl Drop for Over<'_> {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Relaxed);
            }
        }
        let over = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let ended = || Ok(over.load(Ordering::Relaxed) || child.try_wait()?.is_some());
                let _ = within(LONG, ended);
                let _ = child.kill();
                let _ = child.wait();
            });
            let _over = Over(&over);
            work()
        })
    }

    /// Another process can have the holder's number before the stop looks
    /// again. Only what is known to be the holder gets a signal.
    #[test]
    fn a_stop_signals_only_the_process_it_found() {
        #[derive(Debug, Clone, Copy, PartialEq)]
        enum Has {
            Nothing,
            Lock,
            /// Another holder has taken the name of the session.
            Successor,
            Socket,
        }
        type Starts = fn(u32) -> Option<u64>;
        // It was found with the start 100.
        let same: Starts = |_| Some(100);
        let another: Starts = |_| Some(200);
        let later: Starts = |n| Some(if n == 0 { 100 } else { 200 });
        let unknown: Starts = |_| None;
        let case = |starts: Starts, has: Has, gone: bool, signals: &str| {
            let what = format!("{:?}, {has:?}", [starts(0), starts(1)]);
            let mut child = Command::new("/bin/sh")
                .args([
                    "-c",
                    "trap 'echo TERM' TERM; echo; while :; do sleep 0.1; done",
                ])
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            // It only notes the first signal from here on.
            let mut said = child.stdout.take().unwrap();
            said.read_exact(&mut [0]).unwrap();
            let pid = Pid::from_raw(i32::try_from(child.id()).unwrap());
            let holder = Process {
                pid,
                started: Some(100),
            };
            let asked = Cell::new(0);
            let started = || starts(asked.replace(asked.get() + 1));
            let looks = Cell::new(0);
            let held = || {
                looks.set(looks.get() + 1);
                Ok(has == Has::Successor || (has == Has::Lock && alive(pid)))
            };
            let listens = || has == Has::Socket && alive(pid);
            let (ended, left) = beside(child, || {
                let ended = end(holder, started, held, listens, Duration::from_secs(2));
                let left = alive(pid);
                if left {
                    // Time to note a signal.
                    pause(500);
                }
                (ended.unwrap(), left)
            });
            let mut got = String::new();
            said.read_to_string(&mut got).unwrap();
            let got = got.replace('\n', " ") + if left { "" } else { "KILL" };
            assert_eq!((ended, got.trim_end()), (gone, signals), "{what}");
            if gone && left && has == Has::Nothing {
                let most = usize::from(signals == "TERM");
                assert_eq!(looks.get(), most, "{what}: the wait ends at once");
            }
        };
        std::thread::scope(|scope| {
            for (starts, has, gone, signals) in [
                (same, Has::Nothing, true, "TERM KILL"),
                (same, Has::Lock, true, "TERM KILL"),
                (same, Has::Successor, true, "TERM KILL"),
                (another, Has::Nothing, true, ""),
                (another, Has::Lock, true, ""),
                (later, Has::Nothing, true, "TERM"),
                (later, Has::Lock, true, "TERM"),
                (unknown, Has::Nothing, false, ""),
                (unknown, Has::Lock, false, ""),
                (unknown, Has::Socket, true, "TERM KILL"),
            ] {
                scope.spawn(move || case(starts, has, gone, signals));
            }
        });
    }

    fn pause(ms: u64) {
        #[expect(clippy::disallowed_methods, reason = "no async runtime in the helper")]
        std::thread::sleep(Duration::from_millis(ms));
    }

    /// Nobody can tell when a process started, so it may be the one that was
    /// noted: its files stay, and it gets no signal.
    #[test]
    fn a_process_whose_start_nobody_can_tell_is_left_alone() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let (files, listener) = stopped(&folder, HeldId::from_bytes([1; 16]));
        drop(listener);
        sys::tests::BLIND.set(true);
        assert_unreachable(&files, "connections are refused");
        let refused = forget(&files, false).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ResourceBusy);
        assert!(files.known().record().is_some());

        // Its number may be another's by now, whoever has the lock.
        let id = HeldId::from_bytes([2; 16]);
        let files = dead(&folder, id);
        let (holder, program) = (sleeps(), Leader::new());
        let noted = |record: Record| {
            files.note_record(&record).unwrap();
            stop(&folder, id).unwrap_err().kind()
        };
        let mut record = Record::of_this_process();
        (record.holder, record.holder_start) = (holder.id(), Some(1));
        beside(holder, || {
            let lock = files.try_lock().unwrap();
            assert_eq!(noted(record.clone()), io::ErrorKind::TimedOut);
            drop(lock);
            assert_eq!(noted(record.clone()), io::ErrorKind::TimedOut);
            let pid = i32::try_from(record.holder).unwrap();
            assert!(alive(Pid::from_raw(pid)));
        });
        // The first process is most often another user's.
        let first = Pid::from_raw(1);
        assert!(exists(first));
        #[cfg(target_os = "macos")]
        assert_eq!(alive(first), nix::unistd::geteuid().is_root());

        // So with a program. The list does not say which process it may be.
        (record.pid, record.pid_start) = (Some(program.id()), Some(1));
        assert_eq!(noted(record), io::ErrorKind::TimedOut);
        assert!(leads(program.0));
        let id = id.to_string();
        let (listed, _) = entries(&folder).unwrap();
        let listed = listed.into_iter().find(|entry| entry.id == id).unwrap();
        assert_eq!(listed.state, State::Orphaned);
        assert_eq!(listed.record.unwrap().pid, None);
        sys::tests::BLIND.set(false);
    }

    /// A script that leads a session, as the program of a holder does, and
    /// ignores the end of its terminal and a polite stop.
    struct Leader(Pid);

    impl Leader {
        fn new() -> Self {
            use nix::spawn::{PosixSpawnAttr, PosixSpawnFileActions, PosixSpawnFlags, posix_spawn};
            // POSIX_SPAWN_SETSID, which `libc` has only for Linux.
            let session = if cfg!(target_os = "linux") {
                0x80
            } else {
                0x400
            };
            let mut attributes = PosixSpawnAttr::init().unwrap();
            let flags = PosixSpawnFlags::from_bits_retain(session);
            attributes.set_flags(flags).unwrap();
            let args = [
                c"/bin/sh",
                c"-c",
                c"trap '' HUP TERM; while :; do sleep 0.1; done",
            ];
            let env = [c"PATH=/bin:/usr/bin"];
            let actions = PosixSpawnFileActions::init().unwrap();
            let pid = posix_spawn(args[0], &actions, &attributes, &args, &env).unwrap();
            let leader = Self(pid);
            assert!(within(LONG, || Ok(leads(pid))).unwrap());
            leader
        }

        fn id(&self) -> u32 {
            self.0.as_raw().unsigned_abs()
        }
    }

    impl Drop for Leader {
        fn drop(&mut self) {
            // Nobody else collects it, so the number is still its own.
            let _ = nix::sys::signal::killpg(self.0, Signal::SIGKILL);
            let _ = nix::sys::wait::waitpid(self.0, None);
        }
    }

    /// What a stop finds as it ends the holder of a session.
    struct Meanwhile {
        /// What the holder does with the record of the session, `$0.json`, as
        /// it ends. `own.json` names its program, `$1.json` is another's.
        then: &'static str,
        /// The record named the program before.
        named: bool,
        /// When the program started was noted.
        dated: bool,
        /// Another app forgets the session as soon as that goes.
        forgets: bool,
    }

    /// Stops such a session. Returns what the stop said, whether its program
    /// and that of the other session run, and what the session's list says.
    fn stopped_while(meanwhile: &Meanwhile) -> (io::Result<bool>, [bool; 2], Option<Entry>) {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let (id, next) = (HeldId::from_bytes([1; 16]), HeldId::from_bytes([2; 16]));
        let files = dead(&folder, id);
        let (program, another) = (Leader::new(), Leader::new());
        let of = |holder: u32, program: &Leader| {
            let mut record = Record::of_this_process();
            (record.holder, record.holder_start) = (holder, sys::noted_start(holder));
            record.pid = Some(program.id());
            record.pid_start = sys::noted_start(program.id());
            record
        };
        let next_record = of(std::process::id(), &another);
        Files::new(&folder, next).note_record(&next_record).unwrap();
        let script = format!(
            "trap '{}; exit' TERM; echo; while :; do sleep 0.1; done",
            meanwhile.then
        );
        let mut holder = Command::new("/bin/sh")
            .args(["-c", &script, &id.to_string(), &next.to_string()])
            .current_dir(&folder)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut said = holder.stdout.take().unwrap();
        said.read_exact(&mut [0]).unwrap();
        let mut record = of(holder.id(), &program);
        if !meanwhile.dated {
            record.pid_start = None;
        }
        files.note_record(&record).unwrap();
        std::fs::rename(folder.join(format!("{id}.json")), folder.join("own.json")).unwrap();
        if !meanwhile.named {
            (record.pid, record.pid_start) = (None, None);
        }
        files.note_record(&record).unwrap();
        let over = AtomicBool::new(false);
        let stopped = std::thread::scope(|scope| {
            if meanwhile.forgets {
                scope.spawn(|| {
                    while !over.load(Ordering::Relaxed) {
                        let _ = drop_record(&folder, id, false);
                    }
                });
            }
            let stopped = beside(holder, || stop(&folder, id));
            over.store(true, Ordering::Relaxed);
            stopped
        });
        if meanwhile.forgets && stopped.is_ok() {
            // It has none now, or is forgotten at last.
            drop_record(&folder, id, false).unwrap();
            assert_eq!(files.known(), Known::Nothing);
        }
        let boot = place::boot();
        let listed = entry(&files, id, &boot, Instant::now() + LONG);
        (
            stopped,
            [&program, &another].map(|one| leads(one.0)),
            listed,
        )
    }

    #[test]
    fn a_program_noted_between_the_looks_at_file_and_holder_is_known() {
        let mut record = Record::of_this_process();
        let before = Known::Record(Box::new(record.clone()));
        record.pid = Some(33);
        let after = Known::Record(Box::new(record));
        let looks = Cell::new(0);
        let read = || {
            let first = looks.replace(looks.get() + 1) == 0;
            if first { before.clone() } else { after.clone() }
        };
        assert_eq!(last_known(read, |_| false).as_ref(), Some(&after));
        assert_eq!(looks.get(), 3);
        assert_eq!(last_known(read, |_| true), None);
    }

    /// As its holder ends, the session is forgotten, or its name is taken by
    /// another holder, or this one notes the program it has just started.
    #[test]
    fn a_stop_ends_the_program_of_the_holder_it_ended_and_no_other() {
        for (then, named, forgets) in [
            ("rm $0.json", true, false),
            ("mv -f $1.json $0.json", true, false),
            ("mv -f own.json $0.json", false, false),
            ("mv -f own.json $0.json", false, true),
        ] {
            let what = format!("{then}, {forgets}");
            let (stopped, run, _) = stopped_while(&Meanwhile {
                then,
                named,
                dated: true,
                forgets,
            });
            assert!(stopped.unwrap(), "{what}");
            assert_eq!(run, [false, true], "{what}");
        }
    }

    /// Its program goes on, and nobody can tell which it is.
    #[test]
    fn a_stop_that_cannot_tell_the_program_fails() {
        for named in [false, true] {
            let (stopped, run, listed) = stopped_while(&Meanwhile {
                then: "mv -f own.json $0.json",
                named,
                dated: false,
                forgets: true,
            });
            assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::TimedOut);
            assert_eq!(run, [true, true]);
            let listed = listed.expect("it is not forgotten");
            assert_eq!(listed.state, State::Orphaned);
            assert_eq!(listed.record.unwrap().pid, None);
        }
        // The record that would name it is gone.
        let (stopped, run, _) = stopped_while(&Meanwhile {
            then: "rm $0.json",
            named: false,
            dated: true,
            forgets: false,
        });
        assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(run, [true, true]);
    }

    /// Its program may go on, unless the machine started again since.
    #[test]
    fn a_session_with_an_unreadable_record_is_not_taken_for_over() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        let files = Files::new(&folder, id);
        let path = folder.join(format!("{id}.json"));
        let listed = || {
            let (mut listed, _) = entries(&folder).unwrap();
            let one = listed.pop().unwrap();
            (one.state, one.restarted)
        };
        std::fs::write(&path, "").unwrap();
        let stopped = stop(&folder, id).unwrap_err();
        assert_eq!(stopped.kind(), io::ErrorKind::InvalidData);
        assert_eq!(listed(), (State::Orphaned, false));
        let refused = drop_record(&folder, id, false).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ResourceBusy);
        drop_record(&folder, id, true).unwrap();
        assert_eq!(files.known(), Known::Nothing);

        let written = |at| std::fs::File::create(&path).unwrap().set_modified(at);
        let before = place::started().unwrap() - Duration::from_secs(3600);
        written(before).unwrap();
        assert!(!stop(&folder, id).unwrap());
        // Unless this machine runs for a month already.
        if before.elapsed().unwrap() < Duration::from_millis(OLD) {
            assert_eq!(listed(), (State::Lost, true));
            drop_record(&folder, id, false).unwrap();
            assert_eq!(files.known(), Known::Nothing);
        }
        // Nobody asked for it in all that time.
        written(std::time::UNIX_EPOCH).unwrap();
        assert!(entries(&folder).unwrap().0.is_empty());
        assert_eq!(files.known(), Known::Nothing);
    }

    #[test]
    fn a_stop_succeeds_only_when_the_program_is_gone() {
        let program = Leader::new();
        let known = |started| {
            Some(Process {
                pid: program.0,
                started,
            })
        };
        // Another process has its number when the stop looks again.
        let asked = Cell::new(false);
        let replaced = || known(Some(1)).filter(|_| !asked.replace(true));
        assert!(end_left(|| None).is_ok());
        assert!(end_left(replaced).is_ok());
        let refused = end_left(|| known(None)).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::TimedOut);
        assert!(leads(program.0), "it was not known to be the program");
        assert!(end_left(|| known(Some(1))).is_ok());
        assert!(!leads(program.0));
    }

    /// A holder without its lock file ends while a list waits for that.
    #[test]
    fn a_list_keeps_the_end_that_a_holder_notes_meanwhile() {
        for _ in 0..10 {
            let dir = TestDir::new();
            let folder = dir.path().join("hold");
            sys::create_private_dir(&folder).unwrap();
            let files = dead(&folder, HeldId::from_bytes([1; 16]));
            let mut holder = Command::new("/bin/sleep").arg("100").spawn().unwrap();
            let mut record = files.known().record().unwrap();
            record.holder = holder.id();
            record.holder_start = sys::noted_start(holder.id());
            files.note_record(&record).unwrap();
            let listed = std::thread::scope(|scope| {
                scope.spawn(|| {
                    #[expect(
                        clippy::disallowed_methods,
                        reason = "no async runtime in the helper"
                    )]
                    std::thread::sleep(Duration::from_millis(30));
                    record.exit = Some(place::Ending {
                        code: Some(7),
                        signal: None,
                        at: place::now_ms(),
                    });
                    files.write_record(&record).unwrap();
                    holder.kill().unwrap();
                    holder.wait().unwrap();
                });
                entries(&folder).unwrap().0[0].state
            });
            // On a slow machine the list is over before the holder ends.
            assert!(matches!(listed, State::Ended | State::Unreachable));
            let (after, _) = entries(&folder).unwrap();
            let end = after[0].record.as_ref().unwrap().exit.as_ref().unwrap();
            assert_eq!((after[0].state, end.code), (State::Ended, Some(7)));
        }
    }

    /// A start that is refused takes the lock file of the dead holder with it.
    #[test]
    fn a_dead_session_gets_old_also_without_its_lock_file() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        let files = dead(&folder, id);
        place::claim(&folder, id).unwrap_err();
        assert!(!files.lock().exists());
        assert_eq!(entries(&folder).unwrap().0[0].state, State::Lost);
        assert!(!files.lock().exists());
        let mut record = files.known().record().unwrap();
        let lost = record.lost.expect("the list notes when");
        assert_eq!(entries(&folder).unwrap().0[0].state, State::Lost);
        assert_eq!(files.known().record().unwrap().lost, Some(lost));
        record.lost = Some(lost - OLD - 1);
        // Only the record tells of a program that goes on.
        let program = Leader::new();
        record.pid = Some(program.id());
        record.pid_start = sys::noted_start(program.id());
        files.note_record(&record).unwrap();
        assert_eq!(entries(&folder).unwrap().0[0].state, State::Orphaned);
        drop(program);
        assert_eq!(entries(&folder).unwrap().0.len(), 0);
        assert_eq!(files.known(), Known::Nothing);
    }
}

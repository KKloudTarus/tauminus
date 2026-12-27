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

/// Whether the process that wrote the record still runs.
fn holds(record: &Record, boot: &str) -> bool {
    place::same_boot(&record.boot, boot) && runs(record)
}

/// Whether a process has the number and the start of the one that wrote the
/// record. After a restart of the machine it may be another one.
fn runs(record: &Record) -> bool {
    i32::try_from(record.holder).is_ok_and(|pid| alive(Pid::from_raw(pid)))
        && sys::is_same(record.holder, record.holder_start)
}

/// The same for one that seems to have let go of its lock: it may be ending.
fn stays(record: &Record, boot: &str) -> bool {
    !within(GOING, || Ok(!holds(record, boot))).unwrap_or(false)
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
    let record = files.known().record();
    // Which boot this is takes another program on macOS, so that comes last.
    let lives = |record: &Record| runs(record) && stays(record, &place::boot());
    if files.listens() || record.as_ref().is_some_and(lives) {
        files.remove_lock(lock);
        return Err(busy());
    }
    files.remove(lock, false);
    Ok(())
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
    let held = || -> io::Result<bool> { Ok(files.lock().exists() && files.try_lock()?.is_none()) };
    // Its lock file may have been removed, and made again by someone else.
    if !held()? && !holder.is_some_and(|pid| alive(Pid::from_raw(pid))) {
        let left = record
            .as_ref()
            .is_some_and(|record| record.exit.is_none() && orphaned(record, &place::boot()));
        return if left { end_left(&files) } else { Err(none()) };
    }
    let holder = holder
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "its record is unreadable"))?;
    let started = || sys::started(holder.unsigned_abs());
    if !end(Pid::from_raw(holder), started, held, Duration::from_secs(5))? {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "it did not end"));
    }
    end_left(&files)
}

/// Asks a holder to end and kills one that did not after `time`. Returns
/// whether it is gone. Another process can get its number as soon as it is, so
/// that one's start is compared: `started` says it, and `held` whether someone
/// has the holder's lock.
fn end(
    pid: Pid,
    started: impl Fn() -> Option<u64>,
    held: impl Fn() -> io::Result<bool>,
    time: Duration,
) -> io::Result<bool> {
    let first = started();
    let same = || Some(first? == started()?);
    // With the lock taken it is most likely there, and the start is asked only
    // before the kill.
    let gone = || -> io::Result<bool> { Ok(!held()? && (!alive(pid) || same() == Some(false))) };
    for signal in [Signal::SIGTERM, Signal::SIGKILL] {
        if signal == Signal::SIGKILL {
            match same() {
                Some(true) => {}
                Some(false) => return Ok(true),
                // Nobody can tell: only while it has the lock is it the holder.
                None if held()? => {}
                None => return Ok(!alive(pid)),
            }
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
    use std::os::unix::net::UnixListener;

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
                drop_record(&folder, id).unwrap();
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
        let turn = std::cell::Cell::new(0);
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
        forget(&gone).unwrap();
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
            let error = forget(&files).unwrap_err();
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
            let mut holder = std::process::Command::new("/bin/sleep")
                .arg("100")
                .spawn()
                .unwrap();
            let mut record = files.known().record().unwrap();
            record.holder = holder.id();
            record.holder_start = sys::noted_start(holder.id());
            files.note_record(&record).unwrap();
            if !lock {
                std::fs::remove_file(files.lock()).unwrap();
            }
            std::thread::scope(|scope| {
                scope.spawn(|| holder.wait().unwrap());
                stop(&folder, id).unwrap();
            });
            assert_eq!(
                stop(&folder, id).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
        }
    }

    /// Another process can have the holder's number before the stop looks
    /// again. Only what is known to be the holder is killed.
    #[test]
    fn a_stop_kills_only_the_process_it_asked_to_end() {
        type Starts = fn(u32) -> Option<u64>;
        let same: Starts = |_| Some(100);
        let another: Starts = |n| Some(if n == 0 { 100 } else { 200 });
        let unknown: Starts = |_| None;
        let case = |starts: Starts, locked: bool, gone: bool, killed: bool| {
            let mut child = std::process::Command::new("/bin/sh")
                .args(["-c", "trap '' TERM; echo; while :; do sleep 0.1; done"])
                .stdout(std::process::Stdio::piped())
                .spawn()
                .unwrap();
            // It ignores the first signal from here on.
            let mut ready = [0];
            child.stdout.take().unwrap().read_exact(&mut ready).unwrap();
            let pid = Pid::from_raw(i32::try_from(child.id()).unwrap());
            let asked = std::cell::Cell::new(0);
            let started = || starts(asked.replace(asked.get() + 1));
            let looks = std::cell::Cell::new(0);
            let held = || {
                looks.set(looks.get() + 1);
                Ok(locked && alive(pid))
            };
            std::thread::scope(|scope| {
                scope.spawn(|| child.wait().unwrap());
                let ended = end(pid, started, held, Duration::from_secs(2)).unwrap();
                let left = alive(pid);
                if left {
                    nix::sys::signal::kill(pid, Signal::SIGKILL).unwrap();
                }
                assert_eq!((ended, left), (gone, !killed), "{:?}, {locked}", starts(1));
                if ended && left && !locked {
                    assert_eq!(looks.get(), 1, "another process ends the wait at once");
                }
            });
        };
        std::thread::scope(|scope| {
            for (starts, locked, gone, killed) in [
                (same, false, true, true),
                (same, true, true, true),
                (another, false, true, false),
                (another, true, true, false),
                (unknown, false, false, false),
                (unknown, true, true, true),
            ] {
                scope.spawn(move || case(starts, locked, gone, killed));
            }
        });
    }

    /// A holder without its lock file ends while a list waits for that.
    #[test]
    fn a_list_keeps_the_end_that_a_holder_notes_meanwhile() {
        for _ in 0..10 {
            let dir = TestDir::new();
            let folder = dir.path().join("hold");
            sys::create_private_dir(&folder).unwrap();
            let files = dead(&folder, HeldId::from_bytes([1; 16]));
            let mut holder = std::process::Command::new("/bin/sleep")
                .arg("100")
                .spawn()
                .unwrap();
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
        files.note_record(&record).unwrap();
        assert_eq!(entries(&folder).unwrap().0.len(), 0);
        assert_eq!(files.known(), Known::Nothing);
    }
}

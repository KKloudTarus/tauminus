// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the folder of holders says: which sessions live, which ended, and
//! which were lost. Reading it is also when files of dead holders go.

use std::cell::RefCell;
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
/// How long a stop waits for another one of the same session: as long as that
/// may take.
const OTHER_STOP: Duration = Duration::from_secs(15);
/// Whether a program can outlive its holder. On Windows its job ends it, so
/// there what nobody can tell of it does not matter once the holder is gone.
const OUTLIVES: bool = cfg!(unix);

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
    /// Always: no program of a session that is [`State::Lost`] goes on. A
    /// helper that does not say so may have been unable to tell.
    lost_is_over: bool,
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
        // Its program never ran, or all that is left is the file of a stop that
        // was killed. That goes as this is dropped.
        Known::Nothing => {
            drop(files.stopping());
            return None;
        }
        Known::Broken if !OUTLIVES || files.is_old() => {
            let age = files.written().and_then(|at| at.elapsed().ok());
            let old = age.is_some_and(|age| age > Duration::from_millis(OLD));
            if old && forget(files, false).is_ok() {
                return None;
            }
            return Some(Entry {
                restarted: files.is_old(),
                ..made(State::Lost, None)
            });
        }
        Known::Broken => return Some(made(State::Orphaned, None)),
        Known::Record(record) => *record,
    };
    let known = record.exit.map_or(record.lost, |exit| Some(exit.at));
    let known = known.unwrap_or(now);
    // A same-boot lost program may still run. Only display confirmation or
    // an explicit close may dismiss its unread warning, regardless of age.
    let may_still_run = record.exit.is_none() && place::same_boot(&record.boot, boot);
    // One whose program goes on is refused.
    if !may_still_run && now.saturating_sub(known) > OLD && forget(files, false).is_ok() {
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
    pid: i32,
    /// `None` when nobody could tell.
    started: Option<u64>,
}

impl Process {
    /// The one that has the number now, unless it is known to be another than
    /// the one whose start was noted. Its start is known only if it is surely
    /// that one: nobody can tell when the noted start is missing, or only near.
    fn noted(number: u32, start: Option<u64>, exact: bool) -> Option<Self> {
        let pid = i32::try_from(number).ok()?;
        if pid <= 1 || !exists(pid) {
            return None;
        }
        let started = sys::started(number);
        let same = started
            .zip(start)
            .and_then(|(started, noted)| sys::is_noted(started, noted, exact));
        let started = started.filter(|_| same == Some(true));
        (same != Some(false)).then_some(Self { pid, started })
    }

    /// The one that listens for a session, and the connection to it.
    fn listener(files: &Files) -> Option<(Self, os::Stream)> {
        let line = place::dial(&files.socket()).ok()?;
        let pid = sys::peer_pid(&line).ok().filter(|&pid| pid > 1)?;
        let started = sys::started(pid.unsigned_abs());
        // If it hung up, it may have ended before its start was looked for.
        let started = started.filter(|_| is_open(&line));
        Some((Self { pid, started }, line))
    }

    /// Whether it wrote the record. `None` when nobody can tell: its number
    /// alone may be another's by now.
    fn wrote(&self, record: &Record, boot: &str) -> Option<bool> {
        let number = u32::try_from(self.pid) == Ok(record.holder);
        if !number || !place::same_boot(&record.boot, boot) {
            return Some(false);
        }
        let (started, noted) = self.started.zip(record.holder_start)?;
        sys::is_noted(started, noted, record.exact_starts)
    }
}

/// Whether the holder at the other end has not hung up. It says nothing before
/// it is asked.
fn is_open(mut line: &os::Stream) -> bool {
    let read = line.read(&mut [0]);
    read.is_err_and(|error| error.kind() == io::ErrorKind::WouldBlock)
}

/// The holder that a stop is about: the one that has the session as it begins.
/// When that ends, another may take the session's name, and even its number.
struct Original<'a> {
    files: &'a Files,
    boot: &'a str,
    /// `None` when nobody listens and the record names no process that runs.
    holder: Option<Process>,
    /// The first connection to it. While that is open the holder runs, so its
    /// number is nobody else's.
    line: Option<os::Stream>,
    /// The last record that is known to be its own.
    last: RefCell<Option<Record>>,
}

impl<'a> Original<'a> {
    fn find(files: &'a Files, boot: &'a str) -> Self {
        let record = files.known().record();
        // A holder has no record before its program runs, and the program can
        // write to this folder: the socket knows better.
        if let Some((holder, line)) = Process::listener(files) {
            let its = |record: &Record| holder.wrote(record, boot) == Some(true);
            let original = Self {
                files,
                boot,
                holder: Some(holder),
                line: Some(line),
                last: RefCell::new(record.filter(its)),
            };
            original.look();
            return original;
        }
        let noted = |record: &Record| {
            let here = place::same_boot(&record.boot, boot);
            here.then(|| recorded(record))?
        };
        Self {
            files,
            boot,
            holder: record.as_ref().and_then(noted),
            line: None,
            last: RefCell::new(record),
        }
    }

    fn answers(&self) -> bool {
        self.line.as_ref().is_some_and(is_open)
    }

    /// Whether it wrote a record that was read before this is asked. `None`
    /// when nobody can tell.
    fn wrote(&self, record: &Record) -> Option<bool> {
        let last = self.last.borrow();
        let as_before = last.as_ref().and_then(|last| last.is_of_holder_of(record));
        let by_start = || self.holder.as_ref()?.wrote(record, self.boot);
        as_before
            .or_else(by_start)
            .or_else(|| self.answers().then_some(true))
    }

    /// Keeps what it has written down by now. Its program may start meanwhile.
    fn look(&self) {
        let record = self.files.known().record();
        if let Some(record) = record.filter(|record| self.wrote(record) == Some(true)) {
            self.last.replace(Some(record));
        }
    }

    /// The last record it wrote, once it is gone. The session may be forgotten
    /// by now, and its name taken. `None` when its program never ran. Fails
    /// when that cannot be told.
    fn last_word(self) -> io::Result<Option<Record>> {
        let invalid = |why| Err(io::Error::new(io::ErrorKind::InvalidData, why));
        let known = self.files.known();
        let broken = known == Known::Broken && !self.files.is_old();
        let mut taken = false;
        if let Known::Record(record) = known {
            match self.wrote(&record) {
                Some(true) => return Ok(Some(*record)),
                None if holds(&record, self.boot) || left_program(&record, self.boot).is_some() => {
                    return invalid("nobody can tell which holder wrote its record");
                }
                Some(false) | None => taken = true,
            }
        }
        match self.last.into_inner() {
            // It noted its program right before that runs, and nobody saw that.
            Some(last) if OUTLIVES && last.pid.is_none() && last.exit.is_none() => {
                invalid("its record is gone, and nobody can tell what it ran")
            }
            None if OUTLIVES && taken && self.holder.is_some() => {
                invalid("its record may be another holder's, and nobody can tell what it ran")
            }
            None if OUTLIVES && broken => Err(unreadable()),
            last => Ok(last),
        }
    }
}

/// Whether a process has the number of the one that wrote the record, unless it
/// is known to be another. After a restart of the machine it may be one.
fn runs(record: &Record) -> bool {
    recorded(record).is_some()
}

/// That process. A holder runs as the owner of its files, so it is none of
/// another user's.
fn recorded(record: &Record) -> Option<Process> {
    let holder = Process::noted(record.holder, record.holder_start, record.exact_starts)?;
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
    let noted = || Process::noted(number, record.pid_start, record.exact_starts);
    let program = there.then(noted)??;
    let told = OUTLIVES || program.started.is_some();
    (told && leads(program.pid)).then_some(program)
}

/// Whether it runs and leads a session.
#[cfg(unix)]
fn leads(pid: i32) -> bool {
    let id = Pid::from_raw(pid);
    nix::unistd::getsid(Some(id)) == Ok(id) && exists(pid)
}

/// Whether it runs. A program of a holder has no session of its own on
/// Windows; its start time tells it apart.
#[cfg(windows)]
fn leads(pid: i32) -> bool {
    exists(pid)
}

/// Whether it runs, and as this user.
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

/// Whether it runs, also as another user: `sudo` may have taken the place of
/// the shell.
#[cfg(unix)]
fn exists(pid: i32) -> bool {
    let pid = Pid::from_raw(pid);
    let there = nix::sys::signal::kill(pid, None);
    matches!(there, Ok(()) | Err(nix::Error::EPERM)) && !zombie(pid)
}

/// Whether it runs, also if this account may not look at it.
#[cfg(windows)]
fn exists(pid: i32) -> bool {
    let Ok(pid) = u32::try_from(pid) else {
        return false;
    };
    match crate::winsys::Process::open(pid, false) {
        Ok(process) => process.running(),
        Err(error) => error.raw_os_error() != Some(NO_PROCESS),
    }
}

/// What Windows says of a number that no process has.
#[cfg(windows)]
const NO_PROCESS: i32 = 87;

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
/// so then it stays, unless the user was `told`. While a stop runs it stays
/// all the same: that may not have read yet which program to end.
fn forget(files: &Files, told: bool) -> io::Result<()> {
    let busy = |why| io::Error::new(io::ErrorKind::ResourceBusy, why);
    let runs_still = || busy("this session still runs");
    let lock = lock_of_dead(files, MOMENT)?.ok_or_else(runs_still)?;
    let lives = |known: &Known| {
        // Which boot this is takes another program on macOS, so that comes last.
        let holds = |record: &Record| runs(record) && stays(record, &place::boot());
        files.listens() || matches!(known, Known::Record(record) if holds(record))
    };
    let mut stopping = None;
    let refused = match last_known(|| files.known(), lives) {
        None => Some(runs_still()),
        Some(known) => {
            let goes_on = match &known {
                Known::Nothing => false,
                Known::Broken => OUTLIVES && !files.is_old(),
                Known::Record(record) => {
                    record.program().is_some() && left_program(record, &place::boot()).is_some()
                }
            };
            if goes_on && told {
                stopping = files.stopping().ok().flatten();
            }
            (goes_on && stopping.is_none()).then(|| busy("its program may still run"))
        }
    };
    let Some(refused) = refused else {
        if let Err(error) = files.remove_record() {
            files.remove_lock(lock);
            return Err(error);
        }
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
        lost_is_over: true,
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
/// can tell. With [`TimedOut`](io::ErrorKind::TimedOut) it is still on its way,
/// and any other error says that this cannot end it.
pub(crate) fn stop(folder: &Path, id: HeldId) -> io::Result<bool> {
    check(folder)?;
    let boot = place::boot();
    let files = Files::new(folder, id);
    // Before the first look. Without this lock a concurrent --told could
    // remove the only record of a program that starts while the stop runs.
    let mut stopping = files.stopping()?;
    // Not after a wait: another holder may have the session's name by then.
    let original = Original::find(&files, &boot);
    let alone = within(OTHER_STOP, || {
        if stopping.is_none() {
            original.look();
            stopping = files.stopping()?;
        }
        Ok(stopping.is_some())
    })?;
    if !alone {
        let reason = "another stop of this session goes on";
        return Err(io::Error::new(io::ErrorKind::TimedOut, reason));
    }
    let (held, record) = end_holder(original)?;
    let left = || left_program(record.as_ref()?, &boot);
    let ran = held || left().is_some();
    end_left(left)?;
    Ok(ran)
}

/// Ends the holder of a session. Returns whether there was one, and the last
/// that it wrote down.
fn end_holder(original: Original<'_>) -> io::Result<(bool, Option<Record>)> {
    let files = original.files;
    let held = || -> io::Result<bool> { Ok(files.lock().exists() && files.try_lock()?.is_none()) };
    // Its lock file may have been removed, and made again by someone else. A
    // list that looks has the lock for a moment.
    let there = original.holder.is_some_and(|holder| exists(holder.pid));
    if !there && within(MOMENT, || Ok(!held()?))? {
        // It may have written since the first look.
        return Ok((false, original.last_word()?));
    }
    let holder = original.holder.ok_or_else(unreadable)?;
    let ended = end(
        holder,
        || sys::started(holder.pid.unsigned_abs()),
        || {
            original.look();
            held()
        },
        || original.answers(),
        Duration::from_secs(5),
    )?;
    if !ended {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "it did not end"));
    }
    Ok((true, original.last_word()?))
}

fn unknown_holder() -> io::Error {
    let reason = "nobody can tell which process its holder is";
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn unreadable() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "its record is unreadable")
}

/// Asks a holder to end and kills one that did not after `time`. Returns
/// whether it is gone. Another process can get its number as soon as it is, so
/// the start is compared before each signal: `started` says the one of the
/// process that has the number now. Where nobody can tell, `answers` says
/// whether the holder still has the connection it was found by. `held` says
/// whether someone has the lock, who need not be the holder.
#[cfg(unix)]
fn end(
    holder: Process,
    started: impl Fn() -> Option<u64>,
    held: impl Fn() -> io::Result<bool>,
    answers: impl Fn() -> bool,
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
            None if answers() => {}
            // It may be the holder, just closing.
            None if within(time, gone)? => return Ok(true),
            None => return Err(unknown_holder()),
        }
        match nix::sys::signal::kill(Pid::from_raw(pid), signal) {
            Ok(()) | Err(nix::Error::ESRCH) => {}
            Err(error) => return Err(error.into()),
        }
        if within(time, gone)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The same with one handle: while it is open, no other process gets the
/// number, so the start is compared once.
#[cfg(windows)]
fn end(
    holder: Process,
    _started: impl Fn() -> Option<u64>,
    held: impl Fn() -> io::Result<bool>,
    answers: impl Fn() -> bool,
    time: Duration,
) -> io::Result<bool> {
    let target = Holder::open(holder.pid.unsigned_abs(), holder.started)?;
    // Only for the look at the record: the lock file may be going.
    let look = || drop(held());
    let Some(target) = confirmed(target, holder.started, answers) else {
        // With a start to compare, that one is gone. Without, it may be the
        // holder, just closing.
        let gone = within(time, || {
            look();
            Ok(holder.started.is_some() || !alive(holder.pid))
        })?;
        return gone.then_some(true).ok_or_else(unknown_holder);
    };
    let gone = || {
        look();
        Ok(!target.process.running())
    };
    for firmly in [false, true] {
        target.end(firmly)?;
        if within(time, gone)? {
            return Ok(true);
        }
    }
    Ok(false)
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
            Err(error) if error.raw_os_error() == Some(NO_PROCESS) => return Ok(None),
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

/// `target` if it is the holder, with no start to check it by: then it may
/// have ended before it was opened and its number gone to another process.
/// If it still `answers` on its first connection now, it had not.
#[cfg(windows)]
fn confirmed(
    target: Option<Holder>,
    started: Option<u64>,
    answers: impl FnOnce() -> bool,
) -> Option<Holder> {
    target.filter(|_| started.is_some() || answers())
}

/// Ends the program a holder left, and what it started. Not where nobody can
/// tell its `start`: it may be another process.
#[cfg(unix)]
fn end_program(pid: i32, start: Option<u64>) {
    if start.is_some() {
        let _ = nix::sys::signal::killpg(Pid::from_raw(pid), Signal::SIGKILL);
    }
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
    end_program(pid, program.started);
    if within(Duration::from_secs(1), over)? || left().is_none() {
        return Ok(());
    }
    // It is another user's, or nobody can tell which process it is.
    let reason = "its program cannot be ended";
    Err(io::Error::new(io::ErrorKind::PermissionDenied, reason))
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
    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn a_stop_that_cannot_create_its_lock_fails() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        // A directory cannot be opened as the stop's lock file, on either OS.
        std::fs::create_dir(folder.join(format!("{id}.stop"))).unwrap();
        assert!(stop(&folder, id).is_err());
    }

    #[cfg(windows)]
    #[test]
    fn a_list_retries_a_failed_record_write_after_lock_contention() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        let files = Files::new(&folder, id);
        let record = Record::of_this_process();
        files.write_record(&record).unwrap();
        // Readers still work; both replacing and overwriting the file fail.
        let blocked = std::fs::File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(folder.join(format!("{id}.json")))
            .unwrap();
        assert!(files.note_record(&record).is_err());
        let boot = place::boot();
        let lists = |state| {
            std::thread::scope(|scope| {
                let list = || {
                    let until = Instant::now() + Duration::from_secs(1);
                    let found = entry(&files, id, &boot, until).unwrap();
                    assert_eq!(found.state, state);
                };
                let one = scope.spawn(list);
                let two = scope.spawn(list);
                one.join().unwrap();
                two.join().unwrap();
            });
        };
        let lock = files.try_lock().unwrap().unwrap();
        lists(State::Unreachable);
        drop(lock);
        lists(State::Lost);
        assert_eq!(files.known().record().unwrap().lost, None);
        assert!(files.lock().exists(), "the next list must retry the write");

        drop(blocked);
        let found = entry(&files, id, &boot, Instant::now()).unwrap();
        assert_eq!(found.state, State::Lost);
        assert!(files.known().record().unwrap().lost.is_some());
        assert!(!files.lock().exists());
        drop_record(&folder, id, false).unwrap();
        assert!(entry(&files, id, &boot, Instant::now()).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn a_session_forgotten_while_a_list_retries_its_record_write_does_not_come_back() {
        use std::os::windows::fs::OpenOptionsExt as _;
        use std::sync::Barrier;
        use windows_sys::Win32::Storage::FileSystem::FILE_SHARE_READ;

        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let boot = place::boot();
        let barrier = Barrier::new(2);
        for n in 0..50u8 {
            let id = HeldId::from_bytes([n; 16]);
            let files = Files::new(&folder, id);
            let record = Record::of_this_process();
            files.write_record(&record).unwrap();
            let blocked = std::fs::File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ)
                .open(folder.join(format!("{id}.json")))
                .unwrap();
            assert!(files.note_record(&record).is_err());
            // The first list cannot note the loss, and leaves its lock file.
            let failed = entry(&files, id, &boot, Instant::now()).unwrap();
            assert_eq!(failed.state, State::Lost, "round {n}");
            assert!(files.known().record().unwrap().lost.is_none(), "round {n}");
            assert!(files.lock().exists(), "round {n}");
            drop(blocked);
            std::thread::scope(|scope| {
                let list = scope.spawn(|| {
                    barrier.wait();
                    let until = Instant::now() + Duration::from_secs(1);
                    drop(entry(&files, id, &boot, until));
                });
                let forget = scope.spawn(|| {
                    barrier.wait();
                    drop_record(&folder, id, false)
                });
                list.join().unwrap();
                let _ = forget.join().unwrap();
            });
            // Whichever won, a further forget removes what is left.
            if files.known() != Known::Nothing {
                drop_record(&folder, id, false).unwrap();
            }
            assert_eq!(files.known(), Known::Nothing, "round {n}");
            let (after, _) = entries(&folder).unwrap();
            assert!(
                after.iter().all(|one| one.id != id.to_string()),
                "round {n}: a later list brought the session back"
            );
            assert!(!files.lock().exists(), "round {n}: a lock file stays");
        }
    }

    fn written_by(holder: u32, holder_start: Option<u64>) -> Record {
        Record {
            holder,
            holder_start,
            ..Record::of_this_process()
        }
    }

    #[test]
    fn a_holder_is_there_while_its_first_connection_is_open() {
        let (near, far) = os::pair().unwrap();
        near.set_nonblocking(true).unwrap();
        assert!(is_open(&near));
        drop(far);
        assert!(!is_open(&near));

        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let files = Files::new(&folder, HeldId::from_bytes([1; 16]));
        let listener = os::Listener::bind(files.socket()).unwrap();
        let boot = place::boot();
        let original = Original::find(&files, &boot);
        let me = i32::try_from(std::process::id()).unwrap();
        assert_eq!(original.holder.map(|holder| holder.pid), Some(me));
        assert!(original.answers());
        // It ended, and one that got its number listens in its place.
        drop(listener.accept().unwrap());
        assert!(!original.answers());
        let next = Original::find(&files, &boot);
        assert_eq!(next.holder.map(|holder| holder.pid), Some(me));
        assert!(next.answers());
    }

    #[test]
    fn what_a_stopped_holder_left_is_told_from_its_successors() {
        let dir = TestDir::new();
        let files = Files::new(dir.path(), HeldId::from_bytes([1; 16]));
        let boot = place::boot();
        let (line, far) = os::pair().unwrap();
        line.set_nonblocking(true).unwrap();
        let mut original = Original {
            files: &files,
            boot: &boot,
            holder: None,
            line: Some(line),
            last: RefCell::default(),
        };
        let its = |original: &Original, holder, start| original.wrote(&written_by(holder, start));
        let found = |started| Some(Process { pid: 7, started });
        original.holder = found(Some(1000));
        for connected in [true, false] {
            // Its start tells, since the system said it.
            assert_eq!(its(&original, 7, Some(1000)), Some(true));
            // Another holder took the session's name.
            assert_eq!(its(&original, 8, Some(1000)), Some(false));
            // And it has the same number by now.
            assert_eq!(its(&original, 7, Some(900)), Some(false));
            // Nobody noted a start. Only while it runs its number is its own.
            assert_eq!(its(&original, 7, None), connected.then_some(true));
            original.holder = found(None);
            assert_eq!(its(&original, 7, Some(1000)), connected.then_some(true));
            assert_eq!(its(&original, 8, Some(1000)), Some(false));
            // What it wrote before tells more than its number.
            original.last = RefCell::new(Some(written_by(7, Some(1000))));
            assert_eq!(its(&original, 7, Some(1000)), Some(true));
            assert_eq!(its(&original, 7, None), Some(false));
            assert_eq!(its(&original, 7, Some(1001)), Some(false));
            original.last = RefCell::new(Some(written_by(7, None)));
            assert_eq!(its(&original, 7, None), Some(true));
            let later = Record {
                started: 2,
                ..written_by(7, None)
            };
            assert_eq!(original.wrote(&later), connected.then_some(true));
            (original.holder, original.last) = (found(Some(1000)), RefCell::default());
            if connected {
                original.line = None;
            }
        }
        drop(far);
        original.holder = None;
        assert_eq!(its(&original, 7, Some(1000)), None);
    }

    /// Also when the holder was found by its socket, before it wrote anything.
    #[test]
    fn a_program_that_starts_late_is_known_though_its_record_is_gone() {
        let dir = TestDir::new();
        let files = Files::new(dir.path(), HeldId::from_bytes([1; 16]));
        let boot = place::boot();
        let ran = |pid| Record {
            pid,
            ..written_by(7, Some(1000))
        };
        for before in [Some(ran(None)), None] {
            let (line, far) = os::pair().unwrap();
            line.set_nonblocking(true).unwrap();
            let original = Original {
                files: &files,
                boot: &boot,
                holder: Some(Process {
                    pid: 7,
                    started: Some(1000),
                }),
                line: Some(line),
                last: RefCell::new(before),
            };
            files.write_record(&ran(Some(42))).unwrap();
            original.look();
            drop(far);
            // The session was forgotten, and another holder has its name.
            files.write_record(&written_by(8, Some(1001))).unwrap();
            original.look();
            let last = original.last_word().unwrap();
            assert_eq!(last.and_then(|last| last.pid), Some(42));
        }
    }

    /// Nobody can tell what ran. On Windows it ended with its holder.
    #[test]
    fn a_broken_record_tells_of_a_program_only_where_one_can_be_left() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        std::fs::write(folder.join(format!("{id}.json")), "{").unwrap();
        let (listed, _) = entries(&folder).unwrap();
        let state = if cfg!(windows) {
            State::Lost
        } else {
            State::Orphaned
        };
        assert_eq!((listed[0].state, listed[0].restarted), (state, false));
        assert_eq!(stop(&folder, id).ok(), cfg!(windows).then_some(false));
        assert_eq!(drop_record(&folder, id, false).is_ok(), cfg!(windows));
    }

    /// The program ended with its holder, and a process that this account may
    /// not look at got its number.
    #[cfg(windows)]
    #[test]
    fn a_number_of_the_system_is_no_program_of_a_session() {
        let record = Record {
            pid: Some(4),
            pid_start: Some(1),
            ..Record::of_this_process()
        };
        assert!(left_program(&record, &place::boot()).is_none());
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
    /// it still has that connection once its handle is open. One with a noted
    /// start needs no more.
    #[cfg(windows)]
    #[test]
    fn a_holder_without_a_record_is_confirmed_by_its_socket() {
        let (mut other, start, asked) = waiting();
        let pid = other.id();
        let open = || Holder::open(pid, None).unwrap();
        // It ended, which closed the connection, and `other` has its number.
        assert!(confirmed(open(), None, || false).is_none());
        assert!(!asked.is_set());
        assert!(other.try_wait().unwrap().is_none());
        // Its record says when it started: the connection is not asked.
        let target = confirmed(Holder::open(pid, Some(start)).unwrap(), Some(start), || {
            unreachable!("asked")
        });
        assert!(target.is_some());
        // It still has the connection: it is stopped.
        let target = confirmed(open(), None, || true).unwrap();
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

#[cfg(all(test, unix))]
mod unix_tests {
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
        type Ends = Result<bool, io::ErrorKind>;
        // It was found with the start 100.
        let same: Starts = |_| Some(100);
        let another: Starts = |_| Some(200);
        let later: Starts = |n| Some(if n == 0 { 100 } else { 200 });
        let unknown: Starts = |_| None;
        let refused: Ends = Err(io::ErrorKind::InvalidData);
        let case = |starts: Starts, has: Has, ends: Ends, signals: &str| {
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
            let pid = i32::try_from(child.id()).unwrap();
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
            let answers = || has == Has::Socket && alive(pid);
            let (ended, left) = beside(child, || {
                let ended = end(holder, started, held, answers, Duration::from_secs(2));
                let left = alive(pid);
                if left {
                    // Time to note a signal.
                    pause(500);
                }
                (ended.map_err(|error| error.kind()), left)
            });
            let mut got = String::new();
            said.read_to_string(&mut got).unwrap();
            let got = got.replace('\n', " ") + if left { "" } else { "KILL" };
            assert_eq!((ended, got.trim_end()), (ends, signals), "{what}");
            if ends.is_ok() && left && has == Has::Nothing {
                let most = usize::from(signals == "TERM");
                assert_eq!(looks.get(), most, "{what}: the wait ends at once");
            }
        };
        std::thread::scope(|scope| {
            for (starts, has, ends, signals) in [
                (same, Has::Nothing, Ok(true), "TERM KILL"),
                (same, Has::Lock, Ok(true), "TERM KILL"),
                (same, Has::Successor, Ok(true), "TERM KILL"),
                (another, Has::Nothing, Ok(true), ""),
                (another, Has::Lock, Ok(true), ""),
                (later, Has::Nothing, Ok(true), "TERM"),
                (later, Has::Lock, Ok(true), "TERM"),
                (unknown, Has::Nothing, refused, ""),
                (unknown, Has::Lock, refused, ""),
                (unknown, Has::Successor, refused, ""),
                (unknown, Has::Socket, Ok(true), "TERM KILL"),
            ] {
                scope.spawn(move || case(starts, has, ends, signals));
            }
        });
    }

    /// It closed its socket before its start could be read, and nothing else
    /// tells who it is. It gets no signal, and time to go.
    #[test]
    fn a_holder_that_is_just_closing_is_waited_for() {
        let child = Command::new("/bin/sleep").arg("0.3").spawn().unwrap();
        let holder = Process {
            pid: i32::try_from(child.id()).unwrap(),
            started: None,
        };
        let ended = beside(child, || end(holder, || None, || Ok(false), || false, LONG));
        assert!(ended.unwrap());
    }

    /// A holder that has a session's name when a stop looks again.
    struct Successor {
        what: &'static str,
        /// The new holder got the number of the one that ended.
        same_number: bool,
        /// When the one that ended had started.
        started: Option<u64>,
        /// When the new one says that it did.
        next: Option<u64>,
        /// What the one that ended had written down.
        last: bool,
        ends: Result<bool, io::ErrorKind>,
    }

    /// Such a stop leaves that one and its program alone.
    fn stopped_before(case: &Successor) {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let files = Files::new(&folder, HeldId::from_bytes([1; 16]));
        let (next, program) = (sleeps(), Leader::new());
        let mut record = Record::of_this_process();
        (record.holder, record.holder_start) = (next.id(), case.next);
        record.pid = Some(program.id());
        record.pid_start = sys::noted_start(program.id());
        files.note_record(&record).unwrap();
        let mut gone = sleeps();
        gone.kill().unwrap();
        gone.wait().unwrap();
        let number = if case.same_number { &next } else { &gone }.id();
        let own = Record {
            holder: number,
            holder_start: case.started,
            pid: Some(gone.id()),
            pid_start: Some(1),
            ..Record::of_this_process()
        };
        let boot = place::boot();
        let (line, far) = os::pair().unwrap();
        line.set_nonblocking(true).unwrap();
        drop(far);
        let original = Original {
            files: &files,
            boot: &boot,
            holder: Some(Process {
                pid: i32::try_from(number).unwrap(),
                started: case.started,
            }),
            line: Some(line),
            last: RefCell::new(case.last.then_some(own)),
        };
        let next_pid = i32::try_from(next.id()).unwrap();
        let (ended, runs) = beside(next, || {
            let ended = end_holder(original).and_then(|(held, record)| {
                let left = || left_program(record.as_ref()?, &boot);
                end_left(left).map(|()| held)
            });
            (ended.map_err(|error| error.kind()), alive(next_pid))
        });
        assert_eq!(ended, case.ends, "{}", case.what);
        assert!(runs, "{}: the new holder", case.what);
        assert!(leads(program.0), "{}: its program", case.what);
        assert_eq!(files.known().record(), Some(record), "{}", case.what);
    }

    /// A holder was found, and ended. Another one takes the session's name,
    /// starts its program and runs, before the stop looks again.
    #[test]
    fn a_stop_leaves_the_holder_that_came_after_and_its_program_alone() {
        std::thread::scope(|scope| {
            for one in [
                Successor {
                    what: "it had written nothing",
                    same_number: false,
                    started: Some(1000),
                    next: None,
                    last: false,
                    ends: Err(io::ErrorKind::InvalidData),
                },
                Successor {
                    what: "its program ended too",
                    same_number: false,
                    started: Some(1000),
                    next: None,
                    last: true,
                    ends: Ok(false),
                },
                Successor {
                    what: "the same number, nothing written",
                    same_number: true,
                    started: Some(1000),
                    next: None,
                    last: false,
                    ends: Err(io::ErrorKind::InvalidData),
                },
                Successor {
                    what: "the same number, its program ended too",
                    same_number: true,
                    started: Some(1000),
                    next: None,
                    last: true,
                    ends: Ok(true),
                },
                Successor {
                    what: "the same number, and nobody could tell its start",
                    same_number: true,
                    started: None,
                    next: None,
                    last: false,
                    ends: Err(io::ErrorKind::InvalidData),
                },
                Successor {
                    what: "the same number half a minute later, nothing written",
                    same_number: true,
                    started: Some(1000),
                    next: Some(1030),
                    last: false,
                    ends: Err(io::ErrorKind::InvalidData),
                },
            ] {
                scope.spawn(move || stopped_before(&one));
            }
        });
    }

    /// The first look finds the lock only, then a record that names a program
    /// that runs. Whose that is nobody can tell. The next stop can.
    #[test]
    fn a_stop_does_not_guess_whose_a_new_record_is() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        let files = Files::new(&folder, id);
        let boot = place::boot();
        let original = Original::find(&files, &boot);
        let program = Leader::new();
        let mut record = Record::of_this_process();
        record.pid = Some(program.id());
        record.pid_start = sys::noted_start(program.id());
        files.note_record(&record).unwrap();
        let refused = end_holder(original).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::InvalidData);
        assert!(leads(program.0));
        assert!(stop(&folder, id).unwrap());
        assert!(!leads(program.0));
    }

    /// The record is all a stop has to know the program by. One that was
    /// already told of it may not take it away meanwhile.
    #[test]
    fn the_record_of_a_program_that_goes_on_stays_while_a_stop_runs() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        let files = Files::new(&folder, id);
        let program = Leader::new();
        let mut record = Record::of_this_process();
        record.pid = Some(program.id());
        record.pid_start = sys::noted_start(program.id());
        files.note_record(&record).unwrap();
        let stopping = files.stopping().unwrap().unwrap();
        assert!(files.stopping().unwrap().is_none(), "one at a time");
        let refused = drop_record(&folder, id, true).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::ResourceBusy);
        assert_eq!(files.known().record(), Some(record));
        drop(stopping);
        drop_record(&folder, id, true).unwrap();
        // Neither leaves its file.
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 0);
    }

    /// A second stop is about the holder it found, as the first is: not about
    /// one that has the session's name once it is its turn.
    #[test]
    fn a_stop_waits_for_another_and_ends_no_later_holder() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        let files = Files::new(&folder, id);
        let (first, next, program) = (sleeps(), sleeps(), Leader::new());
        let of = |holder: u32, pid: Option<u32>| {
            let mut record = Record::of_this_process();
            (record.holder, record.holder_start) = (holder, sys::noted_start(holder));
            (record.pid, record.pid_start) = (pid, pid.and_then(sys::noted_start));
            record
        };
        files.note_record(&of(first.id(), None)).unwrap();
        let _lock = files.try_lock().unwrap().unwrap();
        let another = files.stopping().unwrap().unwrap();
        let (mut first, mut next) = (first, next);
        std::thread::scope(|scope| {
            let second = scope.spawn(|| stop(&folder, id));
            pause(300);
            assert!(!second.is_finished());
            // One that was ended has its number until someone asks.
            assert_eq!(first.try_wait().unwrap(), None, "it waits");
            first.kill().unwrap();
            first.wait().unwrap();
            files
                .note_record(&of(next.id(), Some(program.id())))
                .unwrap();
            drop(another);
            let _ = second.join().unwrap();
        });
        assert_eq!(next.try_wait().unwrap(), None, "the later holder");
        assert!(leads(program.0));
        beside(next, || ());
        assert!(leads(program.0));
    }

    /// Also when nobody was there to clean up after it.
    #[test]
    fn the_file_of_a_stop_that_was_killed_goes() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let id = HeldId::from_bytes([1; 16]);
        let left = folder.join(format!("{id}.stop"));
        std::fs::write(&left, "").unwrap();
        assert!(entries(&folder).unwrap().0.is_empty());
        assert!(!left.exists());
        // One that still runs keeps it.
        let stopping = Files::new(&folder, id).stopping().unwrap().unwrap();
        assert!(entries(&folder).unwrap().0.is_empty());
        assert!(left.exists());
        drop(stopping);
        assert!(!left.exists());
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
            assert_eq!(noted(record.clone()), io::ErrorKind::InvalidData);
            drop(lock);
            assert_eq!(noted(record.clone()), io::ErrorKind::InvalidData);
            assert!(alive(i32::try_from(record.holder).unwrap()));
        });
        // The first process is most often another user's.
        assert!(exists(1));
        #[cfg(target_os = "macos")]
        assert_eq!(alive(1), nix::unistd::geteuid().is_root());

        // So with a program. The list does not say which process it may be.
        (record.pid, record.pid_start) = (Some(program.id()), Some(1));
        assert_eq!(noted(record), io::ErrorKind::PermissionDenied);
        assert!(leads(program.0));
        let id = id.to_string();
        let (listed, _) = entries(&folder).unwrap();
        let listed = listed.into_iter().find(|entry| entry.id == id).unwrap();
        assert_eq!(listed.state, State::Orphaned);
        assert_eq!(listed.record.unwrap().pid, None);
        sys::tests::BLIND.set(false);
    }

    /// An earlier release noted the clock's time on macOS. Another process may
    /// have got the number within that minute, so such a start names nobody.
    /// One that the system said still does, also when nobody answers.
    #[test]
    fn a_stop_does_not_take_a_near_start_for_the_same_process() {
        sys::tests::NEAR.set(true);
        for exact in [false, true] {
            for later in if exact { 0..1 } else { 0..2 } {
                let what = format!("exact: {exact}, noted {later} later");
                let dir = TestDir::new();
                let folder = dir.path().join("hold");
                sys::create_private_dir(&folder).unwrap();
                let start = |pid| sys::started(pid).map(|start| start + later);
                let listed = || entries(&folder).unwrap().0.pop();

                // The holder that is noted is gone, and this one has its number.
                let id = HeldId::from_bytes([1; 16]);
                let files = dead(&folder, id);
                let holder = sleeps();
                let mut record = Record::of_this_process();
                record.exact_starts = exact;
                (record.holder, record.holder_start) = (holder.id(), start(holder.id()));
                files.note_record(&record).unwrap();
                let pid = i32::try_from(holder.id()).unwrap();
                let (stopped, state, runs) = beside(holder, || {
                    let state = listed().unwrap().state;
                    let stopped = stop(&folder, id).map_err(|error| error.kind());
                    (stopped, state, alive(pid))
                });
                let ends = |refused| if exact { Ok(true) } else { Err(refused) };
                assert_eq!(state, State::Unreachable, "{what}");
                assert_eq!(stopped, ends(io::ErrorKind::InvalidData), "{what}");
                assert_eq!(runs, !exact, "{what}");

                // The same with the program that a dead holder left.
                let program = Leader::new();
                let mut record = Record::of_this_process();
                record.exact_starts = exact;
                (record.pid, record.pid_start) = (Some(program.id()), start(program.id()));
                files.note_record(&record).unwrap();
                let left = listed().unwrap();
                assert_eq!(left.state, State::Orphaned, "{what}");
                let named = left.record.unwrap().pid;
                assert_eq!(named, exact.then(|| program.id()), "{what}");
                let stopped = stop(&folder, id).map_err(|error| error.kind());
                assert_eq!(stopped, ends(io::ErrorKind::PermissionDenied), "{what}");
                assert_eq!(leads(program.0), !exact, "{what}");
            }
        }
        sys::tests::NEAR.set(false);
    }

    /// A script that leads a session, as the program of a holder does, and
    /// ignores the end of its terminal and a polite stop.
    struct Leader(i32);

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
            let leader = Self(pid.as_raw());
            assert!(within(LONG, || Ok(leads(leader.0))).unwrap());
            leader
        }

        fn id(&self) -> u32 {
            self.0.unsigned_abs()
        }
    }

    impl Drop for Leader {
        fn drop(&mut self) {
            // Nobody else collects it, so the number is still its own.
            let pid = Pid::from_raw(self.0);
            let _ = nix::sys::signal::killpg(pid, Signal::SIGKILL);
            let _ = nix::sys::wait::waitpid(pid, None);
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
        /// Another app forgets the session as soon as that goes, and its user
        /// was told that the program goes on, or not.
        forgets: Option<bool>,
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
            "trap '[ -e $0.stop ] && : > told; {}; exit' TERM; echo; while :; do sleep 0.1; done",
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
            if let Some(told) = meanwhile.forgets {
                let (folder, over) = (&folder, &over);
                scope.spawn(move || {
                    while !over.load(Ordering::Relaxed) {
                        let _ = drop_record(folder, id, told);
                    }
                });
            }
            let stopped = beside(holder, || stop(&folder, id));
            over.store(true, Ordering::Relaxed);
            stopped
        });
        assert!(folder.join("told").exists(), "a stop says that it runs");
        if meanwhile.forgets.is_some() && stopped.is_ok() {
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
            ("rm $0.json", true, None),
            ("mv -f $1.json $0.json", true, None),
            ("mv -f own.json $0.json", false, None),
            ("mv -f own.json $0.json", false, Some(false)),
            ("mv -f own.json $0.json", false, Some(true)),
        ] {
            let what = format!("{then}, {forgets:?}");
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
                forgets: Some(false),
            });
            assert_eq!(stopped.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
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
            forgets: None,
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
        assert_eq!(refused.kind(), io::ErrorKind::PermissionDenied);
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
    /// The same-boot loss stays until it is confirmed or its tab is closed.
    #[test]
    fn a_dead_session_without_its_lock_file_keeps_its_loss_until_confirmed() {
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
        let listed = entries(&folder).unwrap().0;
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].state, State::Lost);
        assert!(files.known().record().is_some());
    }
}

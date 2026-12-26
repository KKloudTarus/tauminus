// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! sysctl, libproc and kqueue for the macOS adapter (ADR 0051, #1052): the
//! [`ProcFs`] that `super::group` reads through, with the same rules as on
//! Linux.
//!
//! Processes come from `sysctl(KERN_PROC)`, not `proc_pidinfo`: libproc
//! refuses another user's process, and a job with a `sudo` or another setuid
//! program in it would then look as if the agent ran alone.
//!
//! An exit wait registers `EVFILT_PROC` with `NOTE_EXIT` on a kqueue of its
//! own, then checks that the process still has the verified start time: the
//! registration holds the process, not its id, so a match means no exit can
//! be missed. A thread waits on the kqueue; dropping the watch triggers a
//! user event on it and joins the thread, so no callback runs once the drop
//! returns. A user event rather than a pipe: macOS cannot create a pipe
//! that a program started at that moment does not inherit, and a held write
//! end would keep the thread, and so the drop, waiting.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::JoinHandle;

use nix::errno::Errno;
use nix::libc;
use nix::sys::event::{EventFilter, EventFlag, FilterFlag, KEvent, Kqueue};
use tauminus_app::ports::{
    ExitCallback, ExitWatch, ExitWatchError, ProcessIdentity, ReadFailure, WaitEnd,
};

use super::group::{NO_SESSION, ProcFs, Refused, Stat};
use super::macos;

/// The user event that ends a wait. Any number: the kqueue holds one.
const CANCEL: usize = 0;

/// This machine's processes.
#[derive(Debug, Default)]
pub(crate) struct Libproc {
    /// The executable paths read so far, by pid and start time, of the
    /// processes still alive. The kernel has no path for a program whose
    /// file is gone, as after `npm update` or `brew upgrade` while it runs.
    paths: Mutex<HashMap<(u32, u64), Program>>,
}

/// The program a process ran when its path was read.
#[derive(Debug, Clone)]
struct Program {
    path: String,
    image: Image,
    /// Its file's device and inode, which a rename keeps.
    file: Option<(u64, u64)>,
}

/// What the kernel says of the program a process runs without its file: only
/// `exec` changes it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Image {
    /// Its short name.
    name: [u8; NAME_LEN],
    /// The path it was started by; `None` for another user's process.
    started_by: Option<Vec<u8>>,
}

impl Image {
    /// Whether this is surely the image `had` was: a path the kernel did not
    /// give says nothing.
    fn is_still(&self, had: &Self) -> bool {
        self.started_by.is_some() && self == had
    }
}

impl Program {
    /// The program now read at `path`. npm renames a package's folder
    /// before it deletes it: the same file under such a name is still the
    /// program read before, whose path says what it is.
    fn updated(had: Option<&Self>, path: String, image: Image) -> Self {
        let file = fs::metadata(&path).ok().map(|m| (m.dev(), m.ino()));
        let path = match had {
            Some(had) if file.is_some() && had.file == file && retired(&path) => had.path.clone(),
            _ => path,
        };
        Self { path, image, file }
    }
}

/// Whether a folder in `path` has the name npm gives one it is about to
/// delete: `.claude-code-Ab3dE9xY` for `claude-code`.
fn retired(path: &str) -> bool {
    path.split('/').any(|part| {
        part.strip_prefix('.')
            .and_then(|part| part.rsplit_once('-'))
            .is_some_and(|(name, hash)| {
                !name.is_empty()
                    && hash.len() == 8
                    && hash.bytes().all(|b| b.is_ascii_alphanumeric())
            })
    })
}

impl Libproc {
    /// [`ProcFs::executable`], with the system call that tells the path.
    fn executable_with(
        &self,
        pid: u32,
        path_of: impl FnOnce(i32) -> Result<String, Errno>,
    ) -> Result<String, Refused> {
        let (process, image) = image_of(pid)?;
        let read = path_of(raw(pid)?);
        let mut paths = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
        match read {
            Ok(path) => {
                // An `exec` between the two reads would keep one program's
                // path for another.
                let known = paths
                    .get(&process)
                    .is_some_and(|had| had.path == path && had.image == image);
                if !known && image_of(pid)? != (process, image.clone()) {
                    return Err(Refused::Failed);
                }
                let program = Program::updated(paths.get(&process), path, image);
                let path = program.path.clone();
                paths.insert(process, program);
                Ok(path)
            }
            // The file is gone. Another image is another program run since,
            // which was never read.
            Err(Errno::ENOENT) => paths
                .get(&process)
                .filter(|program| image.is_still(&program.image))
                .map(|program| program.path.clone())
                .ok_or(Refused::Failed),
            Err(error) => Err(refused(error)),
        }
    }
}

impl ProcFs for Libproc {
    fn processes(&self) -> Option<Vec<Stat>> {
        let list = every_process()?;
        let mut paths = self.paths.lock().unwrap_or_else(PoisonError::into_inner);
        if !paths.is_empty() {
            let alive: HashSet<_> = list.iter().map(|p| (p.pid, p.start)).collect();
            paths.retain(|process, _| alive.contains(process));
        }
        Some(list)
    }

    fn starts_in_order(&self) -> bool {
        false
    }

    fn stat(&self, pid: u32) -> Result<Stat, Refused> {
        read_stat(pid)
    }

    fn executable(&self, pid: u32) -> Result<String, Refused> {
        self.executable_with(pid, macos::executable)
    }

    fn arguments(&self, pid: u32) -> Result<Vec<String>, Refused> {
        let id = raw(pid)?;
        if let Some(bytes) = macos::arguments(id) {
            return Ok(split(&bytes));
        }
        // The kernel says EINVAL for another user's process and for one that
        // is gone alike.
        read_stat(pid)?;
        Err(macos::readable(id).err().map_or(Refused::Failed, refused))
    }

    fn resolve(&self, pid: u32, path: &str) -> Option<String> {
        let path = if path.starts_with('/') {
            PathBuf::from(path)
        } else {
            Path::new(&macos::working_directory(raw(pid).ok()?)?).join(path)
        };
        fs::canonicalize(path)
            .ok()?
            .into_os_string()
            .into_string()
            .ok()
    }

    /// Not read on macOS yet (#1175): a product known only by a file it keeps
    /// open is no run here.
    fn open_files(&self, _pid: u32) -> Result<Vec<String>, Refused> {
        Ok(Vec::new())
    }

    fn watch(
        &self,
        process: ProcessIdentity,
        exited: ExitCallback,
    ) -> Result<Box<dyn ExitWatch>, ExitWatchError> {
        Ok(Box::new(KqueueWatch::start(process, exited)?))
    }
}

/// The callback of a wait, taken by whoever comes first: the exit, which
/// calls it while holding the lock, or a drop that cannot join the thread.
type Callback = Arc<Mutex<Option<ExitCallback>>>;

/// A registered wait: its kqueue, and the thread waiting on it.
struct KqueueWatch {
    queue: Arc<Kqueue>,
    exited: Callback,
    thread: Option<JoinHandle<()>>,
}

impl KqueueWatch {
    fn start(process: ProcessIdentity, exited: ExitCallback) -> Result<Self, ExitWatchError> {
        let failed = |_| ExitWatchError::Failed(ReadFailure::Identity);
        let queue = Kqueue::new().map_err(failed)?;
        let wanted = [
            KEvent::new(
                process.pid() as usize,
                EventFilter::EVFILT_PROC,
                EventFlag::EV_ADD | EventFlag::EV_ONESHOT,
                FilterFlag::NOTE_EXIT,
                0,
                0,
            ),
            KEvent::new(
                CANCEL,
                EventFilter::EVFILT_USER,
                EventFlag::EV_ADD | EventFlag::EV_ONESHOT,
                FilterFlag::empty(),
                0,
                0,
            ),
        ];
        match queue.kevent(&wanted, &mut [], None) {
            Ok(_) => {}
            // Gone, or a zombie whose exit has already been told.
            Err(Errno::ESRCH) => return Err(ExitWatchError::Gone),
            Err(error) => return Err(failed(error)),
        }
        // Whatever the registration holds must be the verified process. Its
        // session does not matter here.
        match read_record(process.pid()).and_then(|record| parse(&record)) {
            Ok(stat) if stat.start == process.started() => {}
            Ok(_) | Err(Refused::Gone) => return Err(ExitWatchError::Gone),
            Err(Refused::Denied | Refused::Failed) => return Err(failed(Errno::EPERM)),
        }
        let queue = Arc::new(queue);
        let exited: Callback = Arc::new(Mutex::new(Some(exited)));
        let (waiting, call) = (Arc::clone(&queue), Arc::clone(&exited));
        let thread = std::thread::Builder::new()
            .name("tauminus-exit-wait".into())
            .spawn(move || wait(&waiting, &call))
            .map_err(|_| ExitWatchError::Failed(ReadFailure::Identity))?;
        Ok(Self {
            queue,
            exited,
            thread: Some(thread),
        })
    }
}

impl ExitWatch for KqueueWatch {}

impl Drop for KqueueWatch {
    fn drop(&mut self) {
        let cancel = KEvent::new(
            CANCEL,
            EventFilter::EVFILT_USER,
            EventFlag::empty(),
            FilterFlag::NOTE_TRIGGER,
            0,
            0,
        );
        // Fails only once the thread has taken the event, which it never
        // does before this, or without memory. Joining would then wait for
        // the process itself, so the thread is left to end with it, with
        // nothing to call.
        if self.queue.kevent(&[cancel], &mut [], None).is_err() {
            let mut exited = self.exited.lock().unwrap_or_else(PoisonError::into_inner);
            *exited = None;
            return;
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Waits for the process's exit or the watch's drop, whichever comes first.
/// A drop seen at the same time as the exit wins: no callback after it. A
/// wait that breaks says so.
fn wait(queue: &Kqueue, exited: &Mutex<Option<ExitCallback>>) {
    let blank = KEvent::new(
        0,
        EventFilter::EVFILT_USER,
        EventFlag::empty(),
        FilterFlag::empty(),
        0,
        0,
    );
    loop {
        let mut events = [blank; 2];
        let count = match queue.kevent(&[], &mut events, None) {
            Err(Errno::EINTR) => continue,
            Err(_) => return tell(exited, WaitEnd::Lost),
            Ok(count) => count,
        };
        let is = |filter| {
            events[..count]
                .iter()
                .any(|event| event.filter() == Ok(filter))
        };
        if is(EventFilter::EVFILT_USER) {
            return;
        }
        if is(EventFilter::EVFILT_PROC) {
            return tell(exited, WaitEnd::Exited);
        }
    }
}

/// Calls the callback, unless a drop took it, and holds the lock meanwhile.
fn tell(exited: &Mutex<Option<ExitCallback>>, end: WaitEnd) {
    let mut exited = exited.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(exited) = exited.take() {
        exited(end);
    }
}

/// One `struct kinfo_proc`, the record `KERN_PROC` returns. The libc crate
/// has no such struct; the size and offsets are those of the SDK's
/// `sys/sysctl.h`, the same on Apple silicon and Intel, and part of the
/// kernel's stable interface. A test compares them with libproc's answer.
const RECORD: usize = 648;
const START_SECONDS: usize = 0;
const START_MICROSECONDS: usize = 8;
const STATE: usize = 36;
const PID: usize = 40;
const NAME: usize = 243;
/// `MAXCOMLEN` and its NUL.
const NAME_LEN: usize = 17;
const PARENT: usize = 560;
const GROUP: usize = 564;
const TERMINAL: usize = 572;
const FOREGROUND: usize = 576;

/// A record's fields, with no session: that takes a call of its own. No
/// record or a zombie's is a process that ended; a malformed one says
/// nothing.
fn parse(record: &[u8]) -> Result<Stat, Refused> {
    let ended =
        record.is_empty() || (record.len() == RECORD && u32::from(record[STATE]) == libc::SZOMB);
    if ended {
        return Err(Refused::Gone);
    }
    fields(record).ok_or(Refused::Failed)
}

fn fields(record: &[u8]) -> Option<Stat> {
    let int = |at: usize| {
        let bytes = record.get(at..at + 4)?;
        Some(i32::from_ne_bytes(bytes.try_into().ok()?))
    };
    if record.len() != RECORD {
        return None;
    }
    let seconds = record.get(START_SECONDS..START_SECONDS + 8)?;
    let seconds = u64::from_ne_bytes(seconds.try_into().ok()?);
    let microseconds = u64::try_from(int(START_MICROSECONDS)?).ok()?;
    Some(Stat {
        pid: u32::try_from(int(PID)?).ok()?,
        parent: u32::try_from(int(PARENT)?).ok()?,
        group: int(GROUP)?,
        session: NO_SESSION,
        // NODEV, -1, is no terminal; `Stat` has 0 for that.
        tty: Some(int(TERMINAL)?).filter(|&tty| tty != -1).unwrap_or(0),
        foreground: int(FOREGROUND)?,
        stopped: u32::from(record[STATE]) == libc::SSTOP,
        start: seconds.checked_mul(1_000_000)?.checked_add(microseconds)?,
    })
}

/// The process that has `pid`, by its start time, and the program it runs.
fn image_of(pid: u32) -> Result<((u32, u64), Image), Refused> {
    let record = read_record(pid)?;
    let process = (pid, parse(&record)?.start);
    let image = Image {
        name: short_name(&record).ok_or(Refused::Failed)?,
        started_by: macos::started_by(raw(pid)?),
    };
    Ok((process, image))
}

/// The kernel's short name for the program in a record.
fn short_name(record: &[u8]) -> Option<[u8; NAME_LEN]> {
    record.get(NAME..NAME + NAME_LEN)?.try_into().ok()
}

/// `stat` with its session, read by `session`, where that says it. A process
/// with no terminal is in no pane and needs none.
fn with_session(stat: Stat, session: impl FnOnce(i32) -> Result<i32, Errno>) -> Stat {
    if stat.tty == 0 {
        return stat;
    }
    let session = raw(stat.pid).ok().and_then(|pid| session(pid).ok());
    Stat {
        session: session.unwrap_or(NO_SESSION),
        ..stat
    }
}

fn every_process() -> Option<Vec<Stat>> {
    let records = macos::process_records(&[libc::KERN_PROC_ALL])?;
    Some(
        records
            .as_chunks::<RECORD>()
            .0
            .iter()
            .filter_map(|record| parse(record).ok())
            .map(|stat| with_session(stat, macos::session))
            .collect(),
    )
}

/// One process's record, empty when there is no such process.
fn read_record(pid: u32) -> Result<Vec<u8>, Refused> {
    macos::process_records(&[libc::KERN_PROC_PID, raw(pid)?]).ok_or(Refused::Failed)
}

fn read_stat(pid: u32) -> Result<Stat, Refused> {
    read_stat_with(pid, macos::session)
}

/// A process on a terminal whose session is refused is not known to have
/// ended, unless its record says so by now.
fn read_stat_with(
    pid: u32,
    session: impl FnOnce(i32) -> Result<i32, Errno>,
) -> Result<Stat, Refused> {
    let stat = with_session(parse(&read_record(pid)?)?, session);
    if stat.tty == 0 || stat.session != NO_SESSION {
        return Ok(stat);
    }
    let now = parse(&read_record(pid)?)?;
    Err(if now.start == stat.start {
        Refused::Failed
    } else {
        Refused::Gone
    })
}

fn raw(pid: u32) -> Result<i32, Refused> {
    i32::try_from(pid).map_err(|_| Refused::Gone)
}

fn refused(error: Errno) -> Refused {
    match error {
        Errno::ESRCH => Refused::Gone,
        Errno::EPERM | Errno::EACCES => Refused::Denied,
        _ => Refused::Failed,
    }
}

/// NUL-terminated arguments, an empty one keeping its place.
fn split(bytes: &[u8]) -> Vec<String> {
    let Some(bytes) = bytes.strip_suffix(&[0]) else {
        return Vec::new();
    };
    bytes
        .split(|&b| b == 0)
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect()
}

#[cfg(test)]
mod tests;

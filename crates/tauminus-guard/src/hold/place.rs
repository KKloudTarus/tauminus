// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Where holders are found: a private folder with three files for each. The
//! holder keeps a `flock` on `<id>.lock` for as long as it lives, listens on
//! `<id>.sock`, and writes what may be known about it to `<id>.json`. Whoever
//! stops it has a `flock` on `<id>.stop` meanwhile.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, OwnedFd};
#[cfg(unix)]
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
#[cfg(windows)]
use std::os::windows::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use nix::fcntl::{FcntlArg, FdFlag, OFlag, fcntl};
#[cfg(unix)]
use nix::sys::socket::{self, AddressFamily, SockFlag, SockType, UnixAddr};
#[cfg(unix)]
use nix::time::{ClockId, clock_gettime};
use serde::{Deserialize, Serialize};
use tauminus_domain::hold::{HeldId, MAX_SOCKET_PATH};

use super::os::{Listener, Stream};
use crate::sys::{self, Lock};

/// Opens without following a link, and without waiting for a pipe.
#[cfg(unix)]
fn no_follow(options: &mut fs::OpenOptions) -> &mut fs::OpenOptions {
    options.custom_flags((OFlag::O_NOFOLLOW | OFlag::O_NONBLOCK | OFlag::O_CLOEXEC).bits())
}

/// Opens a link itself, which [`sys::no_link`] then refuses.
#[cfg(windows)]
fn no_follow(options: &mut fs::OpenOptions) -> &mut fs::OpenOptions {
    options.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT)
}

/// Fails for a file that is a link, where opening it does not.
#[cfg(windows)]
fn opened(file: fs::File) -> io::Result<fs::File> {
    sys::no_link(&file)?;
    Ok(file)
}

/// Opening it already failed for a link.
#[cfg(unix)]
#[expect(
    clippy::unnecessary_wraps,
    reason = "the same call as on Windows, which checks here"
)]
fn opened(file: fs::File) -> io::Result<fs::File> {
    Ok(file)
}

/// What `<id>.json` holds. No secret, and nothing the terminal showed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Record {
    /// The holder. Only while it has the lock.
    pub(super) holder: u32,
    /// The program, once it runs. It leads a session of its own.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pid: Option<u32>,
    /// The starts of those two, by which they are known again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) holder_start: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) pid_start: Option<u64>,
    /// Whether the system said those two. Earlier releases noted the clock's
    /// time on macOS, which fits other processes too.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) exact_starts: bool,
    /// Milliseconds since 1970.
    pub(super) started: u64,
    /// Which start of the machine this belongs to.
    pub(super) boot: String,
    pub(super) version: String,
    pub(super) full_access: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) exit: Option<Ending>,
    /// The holder was told to stop, as when the machine shuts down.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) stopped: bool,
    /// Where the holder failed: a place in its source, never a message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) fault: Option<String>,
    /// When the holder was first found gone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) lost: Option<u64>,
}

impl Record {
    /// Whether it says neither when the program ended nor when the holder was
    /// found gone. While the holder lives, that is so too.
    pub(super) fn undated(&self) -> bool {
        self.exit.is_none() && self.lost.is_none()
    }

    /// Whether the holder that wrote this one wrote `other` too. `None` when
    /// nobody can tell. A holder keeps its number when it becomes another
    /// release, and `started` changes as its program starts.
    pub(super) fn is_of_holder_of(&self, other: &Self) -> Option<bool> {
        let of = |record: &Self| (record.holder, record.holder_start);
        if of(self) != of(other) || self.boot != other.boot {
            return Some(false);
        }
        (self.holder_start.is_some() || self.started == other.started).then_some(true)
    }

    /// The number of its program, unless that is known to have ended.
    pub(super) fn program(&self) -> Option<u32> {
        self.pid.filter(|_| self.exit.is_none())
    }

    /// One of a holder that is gone: this process has its number, and another
    /// start.
    #[cfg(test)]
    pub(super) fn of_this_process() -> Self {
        Self {
            holder: std::process::id(),
            pid: None,
            holder_start: Some(0),
            pid_start: None,
            exact_starts: true,
            started: 1,
            boot: boot(),
            version: "1".into(),
            full_access: false,
            exit: None,
            stopped: false,
            fault: None,
            lost: None,
        }
    }
}

/// A record on disk is filled up to this, so the end of a session can still be
/// written over it when the disk is full.
const RECORD: usize = 1024;
/// More than any record. A file longer than this is not one.
const LONGEST: u64 = 16 * 1024;

/// What is known of a session from its file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Known {
    /// It never ran.
    Nothing,
    /// There is a file, and it cannot be read.
    Broken,
    Record(Box<Record>),
}

impl Known {
    pub(super) fn record(self) -> Option<Record> {
        match self {
            Self::Record(record) => Some(*record),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Ending {
    pub(super) code: Option<i32>,
    pub(super) signal: Option<i32>,
    pub(super) at: u64,
}

/// Why a holder did not start. The text goes to the user.
#[derive(Debug)]
pub(super) enum Refusal {
    /// This id has a holder, or had one: nothing runs twice.
    Used,
    /// The folder is not private.
    Folder(PathBuf),
    /// Longer than a socket's address can be.
    LongPath(PathBuf),
    Io(PathBuf, io::Error),
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Used => write!(f, "this session was started before"),
            Self::Folder(path) => write!(
                f,
                "{} must be a folder only its owner can open",
                path.display()
            ),
            Self::LongPath(path) => write!(
                f,
                "{} is longer than the {MAX_SOCKET_PATH} bytes a socket's path may have",
                path.display()
            ),
            Self::Io(path, error) => write!(f, "{}: {error}", path.display()),
        }
    }
}

pub(super) fn now_ms() -> u64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH);
    since.map_or(0, |t| u64::try_from(t.as_millis()).unwrap_or(u64::MAX))
}

/// The system's own folder for holders.
pub(super) fn default_folder(home: &Path) -> PathBuf {
    let folder = home.join(tauminus_domain::hold::FOLDER);
    #[cfg(all(unix, not(target_os = "macos")))]
    let folder = folder.join(machine());
    folder
}

/// Tells machines that share a home folder apart.
#[cfg(all(unix, not(target_os = "macos")))]
fn machine() -> String {
    use tauminus_domain::hold::{MACHINE_IDS, machine_folder, machine_id};
    let ids = MACHINE_IDS.iter().filter_map(|path| fs::read(path).ok());
    machine_folder(&machine_id(ids))
}

/// A name for this start of the machine: the time it started, in seconds.
#[cfg(windows)]
pub(super) fn boot() -> String {
    let now = now_ms() / 1000;
    let up = crate::winsys::uptime_ms() / 1000;
    format!("at {}", now.saturating_sub(up))
}

/// A name for this start of the machine.
#[cfg(unix)]
pub(super) fn boot() -> String {
    #[cfg(target_os = "macos")]
    if let Some(id) = boot_session() {
        return id;
    }
    if let Ok(id) = fs::read_to_string("/proc/sys/kernel/random/boot_id") {
        return id.trim().into();
    }
    // Elsewhere, the time it started, in seconds.
    let seconds = |clock| clock_gettime(clock).map_or(0, |t| t.tv_sec());
    format!(
        "at {}",
        seconds(ClockId::CLOCK_REALTIME) - seconds(ClockId::CLOCK_MONOTONIC)
    )
}

#[cfg(target_os = "macos")]
fn boot_session() -> Option<String> {
    #[expect(clippy::disallowed_methods, reason = "no async runtime in the helper")]
    let out = std::process::Command::new("/usr/sbin/sysctl")
        .args(["-n", "kern.bootsessionuuid"])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    let id = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !id.is_empty()).then_some(id)
}

/// When this machine started, by the clock as it is now.
#[cfg(windows)]
pub(super) fn started() -> Option<SystemTime> {
    SystemTime::now().checked_sub(Duration::from_millis(crate::winsys::uptime_ms()))
}

/// When this machine started, by the clock as it is now.
#[cfg(unix)]
pub(super) fn started() -> Option<SystemTime> {
    // The one of Linux that goes on while the machine sleeps.
    #[cfg(target_os = "linux")]
    let clock = ClockId::CLOCK_BOOTTIME;
    #[cfg(not(target_os = "linux"))]
    let clock = ClockId::CLOCK_MONOTONIC;
    let up = clock_gettime(clock).ok().map(Duration::from)?;
    SystemTime::now().checked_sub(up)
}

/// Whether two [`boot`] names can mean the same start. A clock that is set
/// moves the time a little. A name and a time cannot be compared: the system
/// did not say its name once. The starts of the processes still tell.
pub(super) fn same_boot(a: &str, b: &str) -> bool {
    let time = |name: &str| name.strip_prefix("at ")?.parse::<i64>().ok();
    match (time(a), time(b)) {
        (Some(a), Some(b)) => a.abs_diff(b) <= 120,
        (None, None) => a == b,
        _ => true,
    }
}

/// The files of one holder: its socket, its lock and its record.
#[derive(Debug, Clone)]
pub(super) struct Files {
    folder: PathBuf,
    id: HeldId,
}

impl Files {
    #[cfg(unix)]
    pub(super) fn folder(&self) -> &Path {
        &self.folder
    }

    pub(super) fn new(folder: &Path, id: HeldId) -> Self {
        Self {
            folder: folder.into(),
            id,
        }
    }

    fn path(&self, extension: &str) -> PathBuf {
        self.folder.join(format!("{}.{extension}", self.id))
    }

    pub(super) fn socket(&self) -> PathBuf {
        self.path("sock")
    }

    pub(super) fn lock(&self) -> PathBuf {
        self.path("lock")
    }

    /// Reads the record. The program can write to this folder too, so a file
    /// that is not a plain short one is not waited for or read.
    pub(super) fn known(&self) -> Known {
        let read = || -> io::Result<Vec<u8>> {
            let file = opened(no_follow(fs::File::options().read(true)).open(self.path("json"))?)?;
            let meta = file.metadata()?;
            if !meta.is_file() || meta.len() > LONGEST {
                return Err(io::ErrorKind::InvalidData.into());
            }
            let mut bytes = Vec::new();
            file.take(LONGEST).read_to_end(&mut bytes)?;
            Ok(bytes)
        };
        match read() {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_or(Known::Broken, |record| Known::Record(Box::new(record))),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Known::Nothing,
            Err(_) => Known::Broken,
        }
    }

    /// Whether the record is older than this start of the machine, so that
    /// nothing of its session runs. For one that cannot say so itself, as a
    /// power cut can leave it. A clock that is set forward by more than the age
    /// of the record deceives it, as on a virtual machine that was paused.
    pub(super) fn is_old(&self) -> bool {
        started()
            .zip(self.written())
            .is_some_and(|(started, written)| written < started)
    }

    /// When the record was written.
    pub(super) fn written(&self) -> Option<SystemTime> {
        let record = fs::symlink_metadata(self.path("json"));
        record.and_then(|meta| meta.modified()).ok()
    }

    /// Replaces the record, so a reader never sees half of one, also after a
    /// power cut. With no room for another file it is written over.
    pub(super) fn write_record(&self, record: &Record) -> io::Result<()> {
        self.replace_record(record, true)
    }

    /// The same without waiting for the disk, which can take long when others
    /// write a lot. A power cut may then leave an empty record, which counts as
    /// a lost session: nothing runs twice, only the reason is not known.
    pub(super) fn note_record(&self, record: &Record) -> io::Result<()> {
        self.replace_record(record, false)
    }

    fn replace_record(&self, record: &Record, durable: bool) -> io::Result<()> {
        let keep = |file: &fs::File| if durable { file.sync_data() } else { Ok(()) };
        let mut bytes = serde_json::to_vec(record)?;
        bytes.resize(bytes.len().max(RECORD), b' ');
        let temporary = self.path("new");
        let replace = || -> io::Result<()> {
            let _ = fs::remove_file(&temporary);
            let mut file = sys::open_private(&temporary)?;
            file.write_all(&bytes)?;
            keep(&file)?;
            fs::rename(&temporary, self.path("json"))
        };
        replace().or_else(|error| {
            let _ = fs::remove_file(&temporary);
            let file = no_follow(fs::File::options().write(true))
                .open(self.path("json"))
                .and_then(opened)
                .map_err(|_| error)?;
            write_at(&file, &bytes)?;
            keep(&file)
        })
    }

    /// Whether anyone listens on the socket. Only a refusal says no.
    pub(super) fn listens(&self) -> bool {
        match dial(&self.socket()) {
            Ok(_) => true,
            Err(error) => !matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ),
        }
    }

    /// Takes the lock if nobody has it. The file could be removed between
    /// opening and locking it, and a lock on a removed file protects nothing,
    /// so the name is checked again under the lock.
    pub(super) fn try_lock(&self) -> io::Result<Option<Lock>> {
        take(&self.lock())
    }

    /// What a stop has from its first look at the session to its last, or from
    /// when another one is done. `None` while that has it.
    pub(super) fn stopping(&self) -> io::Result<Option<Stopping>> {
        let path = self.path("stop");
        Ok(take(&path)?.map(|lock| Stopping { path, _lock: lock }))
    }

    /// Removes the socket, and the record unless it is still to be read. The
    /// lock file goes last, while `lock` is held.
    pub(super) fn remove(&self, lock: Lock, keep_record: bool) {
        let _ = fs::remove_file(self.socket());
        let _ = fs::remove_file(self.path("bind"));
        let _ = fs::remove_file(self.path("new"));
        if !keep_record {
            let _ = fs::remove_file(self.path("json"));
        }
        self.remove_lock(lock);
    }

    /// Removes only the lock file, as when the holder runs without it: a lock
    /// that is free would say that none does.
    pub(super) fn remove_lock(&self, lock: Lock) {
        let _ = fs::remove_file(self.lock());
        drop(lock);
    }

    /// An explicit dismissal must not report success while its record remains.
    pub(super) fn remove_record(&self) -> io::Result<()> {
        match fs::remove_file(self.path("json")) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error),
        }
    }
}

/// While this is there, the record of a program that goes on is not removed: a
/// stop that still looks for it has nothing else to know it by. Its file goes
/// with it.
#[derive(Debug)]
pub(super) struct Stopping {
    path: PathBuf,
    _lock: Lock,
}

impl Drop for Stopping {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// The lock of the file at `path`, see [`Files::try_lock`].
fn take(path: &Path) -> io::Result<Option<Lock>> {
    loop {
        let Some(lock) = sys::try_lock(sys::open_private(path)?)? else {
            return Ok(None);
        };
        match still_named(&lock, path) {
            Ok(true) => return Ok(Some(lock)),
            Ok(false) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
}

/// Writes `bytes` at the start of `file`.
fn write_at(file: &fs::File, bytes: &[u8]) -> io::Result<()> {
    #[cfg(unix)]
    return file.write_all_at(bytes, 0);
    #[cfg(windows)]
    {
        let mut at = 0;
        while at < bytes.len() {
            at += file.seek_write(&bytes[at..], at as u64)?;
        }
        Ok(())
    }
}

/// Whether `lock` is still the file at `path`.
#[cfg(unix)]
fn still_named(lock: &Lock, path: &Path) -> io::Result<bool> {
    let held = lock.metadata()?;
    let named = fs::symlink_metadata(path)?;
    Ok((named.dev(), named.ino()) == (held.dev(), held.ino()))
}

#[cfg(windows)]
fn still_named(lock: &Lock, path: &Path) -> io::Result<bool> {
    sys::same_file(lock, path)
}

/// Connects, then reads and writes without waiting. Windows connects at once
/// or refuses.
#[cfg(windows)]
pub(super) fn dial(path: &Path) -> io::Result<Stream> {
    let stream = Stream::connect(path)?;
    stream.set_nonblocking(true)?;
    Ok(stream)
}

/// Connects without waiting: a stopped holder with a full queue would never
/// answer.
#[cfg(unix)]
pub(super) fn dial(path: &Path) -> io::Result<Stream> {
    let kind = SockFlag::empty();
    let fd = socket::socket(AddressFamily::Unix, SockType::Stream, kind, None)?;
    fcntl(&fd, FcntlArg::F_SETFD(FdFlag::FD_CLOEXEC))?;
    super::pty::nonblocking(&fd)?;
    socket::connect(fd.as_raw_fd(), &UnixAddr::new(path)?)?;
    Ok(fd.into())
}

/// Keep every possible holder, filling any remaining space with old records.
/// The flag says whether any records were omitted.
pub(super) fn ids(folder: &Path, most: usize) -> io::Result<(Vec<HeldId>, bool)> {
    let mut found = BTreeMap::new();
    for entry in fs::read_dir(folder)? {
        let name = entry?.file_name();
        let Some((id, kind)) = name.to_str().and_then(|name| name.split_once('.')) else {
            continue;
        };
        if let Ok(id) = id.parse::<HeldId>() {
            *found.entry(id).or_insert(false) |= matches!(kind, "lock" | "sock");
        }
    }
    let mut ids: Vec<(bool, HeldId)> = found.into_iter().map(|(id, live)| (!live, id)).collect();
    ids.sort_unstable();
    let keep = most.max(ids.partition_point(|(old, _)| !old));
    let more = ids.len() > keep;
    ids.truncate(keep);
    Ok((ids.into_iter().map(|(_, id)| id).collect(), more))
}

/// The place a new holder took.
#[derive(Debug)]
pub(super) struct Place {
    pub(super) files: Files,
    pub(super) lock: Lock,
    pub(super) listener: Listener,
}

#[cfg(unix)]
impl Place {
    /// The place this process already has, from the release before.
    pub(super) fn from_parts(files: Files, lock: OwnedFd, listener: OwnedFd) -> io::Result<Self> {
        // It is the same open file, so this is the lock it has.
        let lock = sys::try_lock(lock.into())?
            .ok_or_else(|| io::Error::other("another process has the lock"))?;
        Ok(Self {
            files,
            lock,
            listener: listener.into(),
        })
    }
}

/// Takes the lock for `id`, then listens. The socket gets its name when it is
/// ready, so whoever finds it can connect.
pub(super) fn claim(folder: &Path, id: HeldId) -> Result<Place, Refusal> {
    let io_at = |path: &Path| {
        let path = path.to_owned();
        move |error| Refusal::Io(path, error)
    };
    let files = Files::new(folder, id);
    let socket = files.socket();
    if socket.as_os_str().as_encoded_bytes().len() > MAX_SOCKET_PATH {
        return Err(Refusal::LongPath(socket));
    }
    sys::create_private_dir(folder).map_err(io_at(folder))?;
    sys::check_folder(folder, sys::euid()).map_err(|_| Refusal::Folder(folder.into()))?;
    let mut lock = None;
    // Someone who only lists the sessions may have it for a moment.
    for _ in 0..10 {
        lock = files.try_lock().map_err(io_at(&files.lock()))?;
        if lock.is_some() {
            break;
        }
        #[expect(clippy::disallowed_methods, reason = "no async runtime in the helper")]
        std::thread::sleep(Duration::from_millis(20));
    }
    let Some(lock) = lock else {
        return Err(Refusal::Used);
    };
    if files.known() != Known::Nothing || files.listens() {
        // It ran, or still does. The lock file is only this attempt's.
        files.remove_lock(lock);
        return Err(Refusal::Used);
    }
    // Not longer than the final name, which was checked.
    let temporary = files.path("bind");
    let _ = fs::remove_file(&temporary);
    let listen = || -> io::Result<Listener> {
        let listener = sys::with_umask(0o177, || Listener::bind(&temporary))?;
        listener.set_nonblocking(true)?;
        fs::rename(&temporary, &socket)?;
        Ok(listener)
    };
    match listen() {
        Ok(listener) => Ok(Place {
            files,
            lock,
            listener,
        }),
        Err(error) => {
            files.remove(lock, false);
            Err(Refusal::Io(socket, error))
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use crate::testdir::TestDir;

    #[test]
    fn explicit_record_removal_reports_failure_and_can_be_retried() {
        let dir = TestDir::new();
        let files = Files::new(dir.path(), id(1));
        fs::create_dir(files.path("json")).unwrap();
        assert!(files.remove_record().is_err());
        assert!(files.path("json").is_dir());
        fs::remove_dir(files.path("json")).unwrap();
        files.write_record(&record()).unwrap();
        files.remove_record().unwrap();
        assert!(!files.path("json").exists());
        files.remove_record().unwrap();
    }

    fn id(n: u8) -> HeldId {
        HeldId::from_bytes([n; 16])
    }

    fn record() -> Record {
        Record {
            holder: 7,
            pid: None,
            holder_start: None,
            pid_start: None,
            exact_starts: true,
            started: 1,
            boot: boot(),
            version: "1".into(),
            full_access: false,
            exit: None,
            stopped: false,
            fault: None,
            lost: None,
        }
    }

    #[test]
    fn a_place_is_private_and_taken_once() {
        let dir = TestDir::new();
        let folder = dir.path().join("a/hold");
        let place = claim(&folder, id(1)).unwrap();
        let mode = |path: &Path| fs::symlink_metadata(path).unwrap().mode() & 0o777;
        assert_eq!(mode(&folder), 0o700);
        assert_eq!(mode(&place.files.socket()), 0o600);
        assert_eq!(mode(&place.files.lock()), 0o600);
        assert!(matches!(claim(&folder, id(1)), Err(Refusal::Used)));
        assert!(claim(&folder, id(2)).is_ok());
        place.files.write_record(&record()).unwrap();
        assert_eq!(place.files.known().record(), Some(record()));
        let files = place.files.clone();
        files.remove(place.lock, true);
        assert_eq!(files.known().record(), Some(record()));
        assert!(!files.lock().exists() && !files.socket().exists());
        // It ended, and its record is not read yet: still not again.
        assert!(matches!(claim(&folder, id(1)), Err(Refusal::Used)));
        assert!(!files.lock().exists());
    }

    #[test]
    fn a_shared_or_long_folder_is_refused() {
        let dir = TestDir::new();
        let folder = dir.path().join("open");
        fs::create_dir(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(claim(&folder, id(1)), Err(Refusal::Folder(_))));
        let link = dir.path().join("link");
        sys::create_private_dir(&dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), &link).unwrap();
        assert!(matches!(claim(&link, id(1)), Err(Refusal::Folder(_))));
        let long = dir.path().join("x".repeat(90));
        assert!(matches!(claim(&long, id(1)), Err(Refusal::LongPath(_))));
        assert!(!long.exists(), "refused before it left anything");
    }

    #[test]
    fn every_lock_and_socket_survives_a_long_list() {
        let dir = TestDir::new();
        let folder = dir.path();
        for n in 1_u128..=513 {
            let files = Files::new(folder, HeldId::from_bytes(n.to_be_bytes()));
            fs::write(
                if n % 2 == 0 {
                    files.lock()
                } else {
                    files.socket()
                },
                "",
            )
            .unwrap();
        }
        let (all, more) = ids(folder, 512).unwrap();
        assert_eq!(all.len(), 513);
        assert!(!more);
        fs::write(Files::new(folder, id(99)).path("json"), "").unwrap();
        assert_eq!(ids(folder, 512).unwrap(), (all, true));
    }

    #[test]
    fn a_file_that_cannot_be_read_is_not_an_unused_name() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let json = |n| Files::new(&folder, id(n)).path("json");
        fs::write(json(1), "").unwrap();
        fs::write(json(2), "x".repeat(100_000)).unwrap();
        std::os::unix::fs::symlink("/dev/zero", json(3)).unwrap();
        nix::unistd::mkfifo(&json(4), nix::sys::stat::Mode::S_IRWXU).unwrap();
        for n in 1..=4 {
            assert_eq!(Files::new(&folder, id(n)).known(), Known::Broken, "{n}");
            assert!(matches!(claim(&folder, id(n)), Err(Refusal::Used)), "{n}");
        }
    }

    #[test]
    fn a_holder_whose_lock_file_was_removed_still_lives() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        let place = claim(&folder, id(1)).unwrap();
        fs::remove_file(place.files.lock()).unwrap();
        assert!(matches!(claim(&folder, id(1)), Err(Refusal::Used)));
        assert!(place.files.listens());
    }

    #[test]
    fn those_that_may_run_come_first() {
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        for n in 0..20 {
            fs::write(Files::new(&folder, id(n)).path("json"), "").unwrap();
        }
        fs::write(Files::new(&folder, id(19)).lock(), "").unwrap();
        let (found, more) = ids(&folder, 5).unwrap();
        assert_eq!((found.len(), found[0], more), (5, id(19), true));
        assert!(!ids(&folder, 20).unwrap().1);
    }

    #[test]
    fn the_usual_homes_are_short_enough() {
        for home in [
            "/Users/a-user-name-of-twenty",
            "/home/corp.example.com/a.person",
        ] {
            let socket = Files::new(&default_folder(Path::new(home)), id(1)).socket();
            assert!(socket.as_os_str().len() <= MAX_SOCKET_PATH, "{socket:?}");
        }
    }

    #[test]
    fn a_lock_on_a_removed_file_is_not_enough() {
        // One side removes the file while others race to lock it: whoever
        // gets a lock holds the file that has the name.
        let dir = TestDir::new();
        let folder = dir.path().join("hold");
        sys::create_private_dir(&folder).unwrap();
        let held = std::sync::atomic::AtomicU32::new(0);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let files = Files::new(&folder, id(1));
                    for _ in 0..500 {
                        if let Some(lock) = files.try_lock().unwrap() {
                            use std::sync::atomic::Ordering::SeqCst;
                            assert_eq!(held.fetch_add(1, SeqCst), 0, "two hold it");
                            held.fetch_sub(1, SeqCst);
                            files.remove(lock, false);
                        }
                    }
                });
            }
        });
    }

    #[test]
    fn the_start_of_the_machine_has_one_name() {
        assert!(same_boot(&boot(), &boot()));
        assert!(same_boot("at 1000", "at 1100"));
        assert!(!same_boot("at 1000", "at 9000"));
        assert!(!same_boot("abc", "xyz"));
        // `sysctl` could not be started for one of them.
        assert!(same_boot("abc", "at 9000") && same_boot("at 9000", "abc"));
    }
}

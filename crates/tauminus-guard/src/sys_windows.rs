// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the session holder needs of the system on Windows, under the names
//! [`sys`](crate::sys) gives it on Unix. An account is its security
//! identifier, and a folder is private when its only entry is that account's.

use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::Deref;
use std::os::windows::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::Path;
use std::sync::OnceLock;

use uds_windows::UnixStream;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};

use crate::winsys::{self, Process};

/// The longest security identifier, `SECURITY_MAX_SID_SIZE`.
const MOST: usize = 68;

/// An account, by its security identifier. Copied as a Unix user number is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Account {
    length: usize,
    sid: [u8; MOST],
}

impl Account {
    /// Nobody: no process runs as this.
    const NOBODY: Self = Self {
        length: 0,
        sid: [0; MOST],
    };

    fn of(sid: &[u8]) -> Self {
        let mut account = Self::NOBODY;
        if let Some(to) = account.sid.get_mut(..sid.len()) {
            to.copy_from_slice(sid);
            account.length = sid.len();
        }
        account
    }
}

/// The account of this process. An account that cannot be read is nobody's.
pub(crate) fn euid() -> Account {
    static OWN: OnceLock<Account> = OnceLock::new();
    *OWN.get_or_init(|| winsys::own_user().map_or(Account::NOBODY, |sid| Account::of(&sid)))
}

/// The account of the process at the other end of `stream`.
pub(crate) fn peer_uid(stream: &UnixStream) -> io::Result<Account> {
    let pid = winsys::peer_pid(stream)?;
    let user = Process::open(pid, false)?.user()?;
    let account = Account::of(&user);
    if account == Account::NOBODY {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(account)
}

/// The process at the other end of `stream`.
pub(crate) fn peer_pid(stream: &UnixStream) -> io::Result<i32> {
    i32::try_from(winsys::peer_pid(stream)?).map_err(io::Error::other)
}

/// When `pid` started, so that a number given to another process later is not
/// taken for it.
pub(crate) fn noted_start(pid: u32) -> Option<u64> {
    Process::open(pid, false).ok()?.started().ok()
}

/// Whether `pid` runs and is the process that started at `noted`.
pub(crate) fn is_same(pid: u32, noted: Option<u64>) -> bool {
    let Some(noted) = noted else { return false };
    Process::open(pid, false)
        .is_ok_and(|process| process.running() && process.started().ok() == Some(noted))
}

/// Why a folder is not private.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unsafe {
    Missing,
    /// A link, or not a folder.
    WrongType,
    /// Another owner, or anyone else may enter it.
    WrongAccess,
}

/// The folder rule: `path` itself, not what a link points to, is a folder
/// that only `owner` may enter.
pub(crate) fn check_folder(path: &Path, owner: Account) -> Result<(), Unsafe> {
    if owner == Account::NOBODY || owner != euid() {
        return Err(Unsafe::WrongAccess);
    }
    let folder = OpenOptions::new()
        .access_mode(0x0002_0000 /* READ_CONTROL */)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .map_err(|_| Unsafe::Missing)?;
    let meta = folder.metadata().map_err(|_| Unsafe::Missing)?;
    if !meta.is_dir() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(Unsafe::WrongType);
    }
    let user = winsys::user_token().map_err(|_| Unsafe::WrongAccess)?;
    winsys::verify_directory(&folder, &user).map_err(|_| Unsafe::WrongAccess)
}

/// Creates `path` for this account only. Its parents are created as the
/// system makes them. A folder that exists keeps its access.
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let user = winsys::user_token()?;
    match winsys::create_directory(path, &user) {
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        other => other,
    }
}

/// Opens `path` for reading and writing, created when missing, never through
/// a link. A new file takes the access of its private folder.
pub(crate) fn open_private(path: &Path, append: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .create(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    if append {
        options.append(true);
    } else {
        options.write(true);
    }
    let file = options.open(path)?;
    no_link(&file)?;
    Ok(file)
}

/// Fails for a link or another reparse point.
pub(crate) fn no_link(file: &File) -> io::Result<()> {
    if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "a link"));
    }
    Ok(())
}

/// An exclusive lock on an open file, released when it is closed.
#[derive(Debug)]
pub(crate) struct Lock(File);

impl Deref for Lock {
    type Target = File;

    fn deref(&self) -> &File {
        &self.0
    }
}

/// Locks `file` without waiting. `Ok(None)` when another process has it.
pub(crate) fn try_lock(file: File) -> io::Result<Option<Lock>> {
    match file.try_lock() {
        Ok(()) => Ok(Some(Lock(file))),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(error)) => Err(error),
    }
}

/// Whether the file `lock` holds is still the one at `path`.
pub(crate) fn same_file(lock: &File, path: &Path) -> io::Result<bool> {
    let named = OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    Ok(winsys::file_id(&named)? == winsys::file_id(lock)?)
}

/// Runs `f`. Files take the access of their folder on Windows.
pub(crate) fn with_umask<T>(_mask: u16, f: impl FnOnce() -> T) -> T {
    f()
}

/// Fills `buffer` with random bytes.
pub(crate) fn random(buffer: &mut [u8]) -> io::Result<()> {
    getrandom::fill(buffer).map_err(|error| io::Error::other(error.to_string()))
}

/// `count` random bytes as lower-case hex.
#[cfg_attr(not(test), expect(dead_code, reason = "the Unix modes use it"))]
pub(crate) fn random_hex(count: usize) -> io::Result<String> {
    let mut bytes = vec![0_u8; count];
    random(&mut bytes)?;
    Ok(hex(&bytes))
}

/// Lower-case hex of `bytes`.
pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, b| {
            let _ = write!(out, "{b:02x}");
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_private_folder_passes_and_a_plain_one_does_not() {
        let base = tempfile::tempdir().unwrap();
        let private = base.path().join("hold");
        create_private_dir(&private).unwrap();
        // Twice is fine, and keeps it as it was.
        create_private_dir(&private).unwrap();
        assert_eq!(check_folder(&private, euid()), Ok(()));
        let plain = base.path().join("plain");
        fs::create_dir(&plain).unwrap();
        assert_eq!(check_folder(&plain, euid()), Err(Unsafe::WrongAccess));
        assert_eq!(
            check_folder(&base.path().join("none"), euid()),
            Err(Unsafe::Missing)
        );
        let file = base.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert_eq!(check_folder(&file, euid()), Err(Unsafe::WrongType));
    }

    #[test]
    fn a_lock_is_taken_once_and_knows_its_file() {
        let base = tempfile::tempdir().unwrap();
        let path = base.path().join("a.lock");
        let lock = try_lock(open_private(&path, false).unwrap())
            .unwrap()
            .unwrap();
        assert!(
            try_lock(open_private(&path, false).unwrap())
                .unwrap()
                .is_none()
        );
        assert!(same_file(&lock, &path).unwrap());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"").unwrap();
        assert!(!same_file(&lock, &path).unwrap());
    }

    #[test]
    fn this_process_is_known_by_its_start() {
        let pid = std::process::id();
        let start = noted_start(pid);
        assert!(start.is_some());
        assert!(is_same(pid, start));
        assert!(!is_same(pid, start.map(|s| s + 1)));
        assert!(!is_same(pid, None));
    }
}

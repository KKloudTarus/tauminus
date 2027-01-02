// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Deletes the files of a checkout one by one, each only while it is as it was checked and
//! no program can still write to it.

use std::fs::File;
use std::io::{Error, ErrorKind, Read as _, Result};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tauminus_app::ports::{CheckoutFiles, CheckoutOutcome, DirIdentity};

#[cfg(not(target_os = "linux"))]
use crate::move_local_exclusive as move_exclusive;

/// Without the link and unlink that [`crate::move_local_exclusive`] falls back to: the second
/// step would delete a file that took the name in between.
#[cfg(target_os = "linux")]
fn move_exclusive(from: &Path, to: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    Ok(renameat_with(CWD, from, CWD, to, RenameFlags::NOREPLACE)?)
}

pub(super) fn files(folder: &Path, listed: &[u8]) -> Result<CheckoutFiles> {
    let mut files = Vec::new();
    for name in listed.split(|byte| *byte == 0) {
        if !name.is_empty()
            && let Some((state, _)) =
                state(&place(folder, name)?).map_err(|error| named(name, &error))?
        {
            files.push((name.to_vec(), state));
        }
    }
    Ok(files)
}

/// Stop at the first changed file. It stays, and so do the ones after it. `deleted`
/// counts the ones before it, which are gone.
pub(super) fn remove_files(
    folder: &Path,
    files: &[(Vec<u8>, String)],
    held: &Path,
    deleted: &mut usize,
) -> Result<CheckoutOutcome> {
    for (name, checked) in files {
        let outcome = remove_file(folder, &place(folder, name)?, checked, held)
            .map_err(|error| named(name, &error))?;
        if !matches!(outcome, CheckoutOutcome::Removed) {
            return Ok(outcome);
        }
        *deleted += 1;
    }
    Ok(CheckoutOutcome::Removed)
}

fn remove_file(folder: &Path, path: &Path, checked: &str, held: &Path) -> Result<CheckoutOutcome> {
    let mut parents = path.ancestors().skip(1).take_while(|at| *at != folder);
    if !parents.all(|at| at.symlink_metadata().is_ok_and(|at| at.is_dir())) {
        return Ok(CheckoutOutcome::Kept);
    }
    // A write to the old name makes a new file from here on, which keeps the checkout.
    match move_exclusive(path, held) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(CheckoutOutcome::Kept),
        renamed => renamed?,
    }
    // The open file keeps writers away until its name is gone.
    let kept = match state(held) {
        Ok(Some((now, file))) if now == checked && file.as_ref().is_none_or(still_unwritten) => {
            match std::fs::remove_file(held) {
                Ok(()) => return Ok(deleted(file, held, path)),
                Err(error) => Err(error),
            }
        }
        other => other.map(|_| CheckoutOutcome::Kept),
    };
    give_back(held, path)?;
    kept
}

/// Start recovery only when the caller has released the project store.
#[cfg(target_os = "linux")]
fn deleted(file: Option<File>, held: &Path, path: &Path) -> CheckoutOutcome {
    match file {
        Some(file) if !still_unwritten(&file) => {
            let (held, path) = (held.to_owned(), path.to_owned());
            CheckoutOutcome::Recover(Box::pin(async move {
                tokio::task::spawn_blocking(move || keep_late_write(file, &held, &path))
                    .await
                    .map_err(|error| {
                        tauminus_app::ports::ExecError::ScopeChanged(error.to_string())
                    })?
                    .map_err(super::not_removed)
            }))
        }
        _ => CheckoutOutcome::Removed,
    }
}

/// Windows refuses the writer instead.
#[cfg(not(target_os = "linux"))]
fn deleted(file: Option<File>, _: &Path, _: &Path) -> CheckoutOutcome {
    drop(file);
    CheckoutOutcome::Removed
}

/// The writer found the file before it lost its name and waits for the lease. It writes to a
/// file without a name, which `path` gets a copy of.
#[cfg(target_os = "linux")]
fn keep_late_write(mut file: File, held: &Path, path: &Path) -> Result<()> {
    use std::os::fd::IntoRawFd as _;
    let copy = copy_after_close(&mut file, held).map_err(|error| {
        // This descriptor is the only remaining way to reach the writer's inode.
        let _ = lease(&file, nix::libc::F_UNLCK);
        let fd = file.into_raw_fd();
        let only = format!("/proc/{}/fd/{fd}", std::process::id());
        let why = format!("{error}. Until Tauminus ends, what a program saved is at {only}");
        Error::new(error.kind(), why)
    })?;
    move_exclusive(&copy, path).map_err(|error| {
        Error::new(
            error.kind(),
            format!("{error}. The saved file is at {}", copy.display()),
        )
    })
}

#[cfg(target_os = "linux")]
#[expect(
    clippy::disallowed_methods,
    reason = "a blocking thread, not an async worker"
)]
fn copy_after_close(file: &mut File, held: &Path) -> Result<PathBuf> {
    use nix::libc::{EAGAIN, F_RDLCK, F_UNLCK};
    loop {
        if let Err(error) = lease(file, F_UNLCK)
            && error.raw_os_error() != Some(EAGAIN)
        {
            return Err(error);
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
        match lease(file, F_RDLCK) {
            Err(error) if error.raw_os_error() == Some(EAGAIN) => continue,
            result => result?,
        }
        if let Some(copy) = copy_beside(file, held)? {
            return Ok(copy);
        }
    }
}

#[cfg(target_os = "linux")]
fn create_recovery(path: &Path) -> Result<File> {
    use std::os::unix::fs::OpenOptionsExt as _;

    File::options()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
}

/// A whole copy, at `held` or a name after it that nothing has.
#[cfg(target_os = "linux")]
fn copy_beside(file: &mut File, held: &Path) -> Result<Option<PathBuf>> {
    let mut place = held.to_owned();
    let mut to = loop {
        match create_recovery(&place) {
            Err(error) if error.kind() == ErrorKind::AlreadyExists => {
                place.as_mut_os_string().push("-");
            }
            created => break created?,
        }
    };
    let copied = (|| {
        std::io::Seek::rewind(file)?;
        std::io::copy(file, &mut to)?;
        to.set_permissions(file.metadata()?.permissions())?;
        read_lease(file)
    })();
    if !matches!(copied, Ok(true)) {
        std::fs::remove_file(&place)?;
        return copied.map(|_| None);
    }
    Ok(Some(place))
}

fn named(name: &[u8], error: &Error) -> Error {
    let name = String::from_utf8_lossy(name);
    Error::new(error.kind(), format!("{name}: {error}"))
}

/// Opens a file to read it, unless a program has it open or mapped for writing. One that opens
/// it for writing afterwards waits on Linux and fails on Windows while this file is open.
#[cfg(target_os = "linux")]
pub(super) fn unwritten(path: &Path) -> Result<(File, DirIdentity)> {
    use nix::libc::{EAGAIN, F_RDLCK};
    use std::os::unix::fs::MetadataExt as _;

    let opened = super::open_pinned_file(path)?;
    if !on_this_computer(nix::sys::statfs::fstatfs(&opened.0)?.filesystem_type()) {
        return Err(Error::new(ErrorKind::Unsupported, UNKNOWN));
    }
    // A second name can lead here from a folder that took the place of the checked one.
    if opened.0.metadata()?.nlink() != 1 {
        return Err(Error::other("The file has another name"));
    }
    match lease(&opened.0, F_RDLCK) {
        Ok(()) => Ok(opened),
        Err(error) if error.raw_os_error() == Some(EAGAIN) => Err(written()),
        Err(error) => Err(Error::new(
            ErrorKind::Unsupported,
            format!("{UNKNOWN} ({error})"),
        )),
    }
}

/// A lease knows only the writers on this computer. A share can grant one while another
/// computer writes, so every other system keeps its files.
#[cfg(target_os = "linux")]
fn on_this_computer(system: nix::sys::statfs::FsType) -> bool {
    use nix::sys::statfs as fs;
    // Not in nix.
    const ZFS: fs::FsType = fs::FsType(0x2fc1_2fc1);
    [
        // The same number for ext2, ext3 and ext4.
        fs::EXT4_SUPER_MAGIC,
        fs::XFS_SUPER_MAGIC,
        fs::BTRFS_SUPER_MAGIC,
        fs::F2FS_SUPER_MAGIC,
        fs::TMPFS_MAGIC,
        fs::OVERLAYFS_SUPER_MAGIC,
        ZFS,
    ]
    .contains(&system)
}

#[cfg(target_os = "linux")]
#[expect(unsafe_code, reason = "nix has no binding for leases")]
fn lease(file: &File, kind: impl Into<nix::libc::c_int>) -> Result<()> {
    use nix::libc::{F_SETLEASE, SIGURG, c_int, fcntl};
    use std::os::fd::AsRawFd as _;
    // Not in libc.
    const F_SETSIG: c_int = 10;
    let fd = file.as_raw_fd();
    // The system announces a waiting writer by SIGIO, which would end this process. Nothing
    // happens on SIGURG.
    // SAFETY: the descriptor is open, and both calls take plain numbers.
    if unsafe { fcntl(fd, F_SETSIG, SIGURG) == 0 && fcntl(fd, F_SETLEASE, kind.into()) == 0 } {
        Ok(())
    } else {
        Err(Error::last_os_error())
    }
}

#[cfg(windows)]
pub(super) fn unwritten(path: &Path) -> Result<(File, DirIdentity)> {
    const SHARING_VIOLATION: i32 = 32;
    super::process_job::open_unwritten_file(path).map_err(|error| {
        if error.raw_os_error() == Some(SHARING_VIOLATION) {
            written()
        } else if error.kind() == ErrorKind::Unsupported {
            Error::new(ErrorKind::Unsupported, UNKNOWN)
        } else {
            error
        }
    })
}

/// shortcut: macOS has no public call for this, so every checkout stays there. Upgrade once it
/// has one.
#[cfg(all(unix, not(target_os = "linux")))]
pub(super) fn unwritten(_: &Path) -> Result<(File, DirIdentity)> {
    Err(Error::new(ErrorKind::Unsupported, UNKNOWN))
}

#[cfg(any(windows, target_os = "linux"))]
fn written() -> Error {
    Error::new(
        ErrorKind::ResourceBusy,
        "a program has this file open and can still write to it",
    )
}

const UNKNOWN: &str = "the system cannot tell whether a program still writes to this file";

/// Whether no writer waits for a file from [`unwritten`].
#[cfg(target_os = "linux")]
fn still_unwritten(file: &File) -> bool {
    read_lease(file).unwrap_or(false)
}

#[cfg(target_os = "linux")]
#[expect(unsafe_code, reason = "nix has no binding for leases")]
fn read_lease(file: &File) -> Result<bool> {
    use nix::libc::{F_GETLEASE, F_RDLCK, c_int, fcntl};
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor is open, and the call takes no pointer.
    match unsafe { fcntl(file.as_raw_fd(), F_GETLEASE) } {
        -1 => Err(Error::last_os_error()),
        kind => Ok(kind == c_int::from(F_RDLCK)),
    }
}

#[cfg(not(target_os = "linux"))]
fn still_unwritten(_: &File) -> bool {
    true
}

/// When the old name is taken again, both files stay.
fn give_back(held: &Path, path: &Path) -> Result<()> {
    match move_exclusive(held, path) {
        Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
        moved => moved,
    }
}

fn place(folder: &Path, name: &[u8]) -> Result<PathBuf> {
    #[cfg(unix)]
    let name = Path::new(<std::ffi::OsStr as std::os::unix::ffi::OsStrExt>::from_bytes(name));
    #[cfg(windows)]
    let name = Path::new(
        std::str::from_utf8(name).map_err(|error| Error::new(ErrorKind::InvalidData, error))?,
    );
    if name
        .components()
        .all(|at| matches!(at, Component::Normal(_)))
    {
        Ok(folder.join(name))
    } else {
        Err(ErrorKind::InvalidInput.into())
    }
}

/// A digest of the file's identity, kind, mode and content, and the file as [`unwritten`] opens
/// it. `None` for a folder, such as a submodule's, and for a name nothing has.
fn state(path: &Path) -> Result<Option<(String, Option<File>)>> {
    use std::fmt::Write as _;

    let metadata = match path.symlink_metadata() {
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        metadata => metadata?,
    };
    let mut hash = Sha256::new();
    let mut opened = None;
    // The identity tells a file from its equal elsewhere, which a replaced folder can lead to.
    let mut identify = |id: DirIdentity| {
        hash.update(id.device.to_le_bytes());
        hash.update(id.inode.to_le_bytes());
    };
    if metadata.is_dir() {
        return Ok(None);
    } else if metadata.is_symlink() {
        #[cfg(unix)]
        identify(DirIdentity {
            device: std::os::unix::fs::MetadataExt::dev(&metadata),
            inode: std::os::unix::fs::MetadataExt::ino(&metadata),
        });
        #[cfg(windows)]
        identify(super::process_job::link_identity(path)?);
        hash.update(b"link");
        hash.update(std::fs::read_link(path)?.as_os_str().as_encoded_bytes());
    } else if metadata.is_file() {
        let (file, id) = unwritten(path)?;
        let file = opened.insert(file);
        identify(id);
        hash.update(b"file");
        #[cfg(unix)]
        hash.update(std::os::unix::fs::MetadataExt::mode(&metadata).to_le_bytes());
        let mut buffer = [0; 16384];
        loop {
            let read = file.read(&mut buffer)?;
            if read == 0 {
                break;
            }
            hash.update(&buffer[..read]);
        }
    } else {
        return Err(Error::other("neither a file nor a link"));
    }
    let mut digest = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(digest, "{byte:02x}").expect("writing a String");
    }
    Ok(Some((digest, opened)))
}

/// Writes a file and waits until nothing has it open. A process that another test starts at
/// that moment has the handle until it runs its program.
#[cfg(test)]
pub(super) fn write(path: impl AsRef<Path>, text: impl AsRef<[u8]>) {
    std::fs::write(&path, text).unwrap();
    while unwritten(path.as_ref()).is_err_and(|error| error.kind() == ErrorKind::ResourceBusy) {
        std::thread::yield_now();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn a_file_leaves_only_while_it_is_as_it_was_checked() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("checkout");
        std::fs::create_dir_all(folder.join("sub")).unwrap();
        for name in ["a", "b", "sub/c"] {
            write(folder.join(name), "base");
        }
        let checked = files(&folder, b"a\0b\0gone\0sub\0sub/c\0").unwrap();
        assert_eq!(checked.len(), 3);
        let held = folder.join("held");
        write(folder.join("b"), "work");
        let mut deleted = 0;
        assert!(matches!(
            remove_files(&folder, &checked, &held, &mut deleted).unwrap(),
            CheckoutOutcome::Kept
        ));
        assert_eq!(deleted, 1);
        let mut left: Vec<_> = std::fs::read_dir(&folder)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        left.sort();
        assert_eq!(left, ["b", "sub"]);
        assert_eq!(std::fs::read(folder.join("b")).unwrap(), b"work");
        assert_eq!(std::fs::read(folder.join("sub/c")).unwrap(), b"base");

        let rest = files(&folder, b"b\0sub/c\0").unwrap();
        assert!(matches!(
            remove_files(&folder, &rest, &held, &mut 0).unwrap(),
            CheckoutOutcome::Removed
        ));
        assert_eq!(std::fs::read_dir(folder.join("sub")).unwrap().count(), 0);
        assert!(files(&folder, b"../outside\0").is_err());
    }

    #[cfg(unix)]
    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn a_folder_replaced_by_a_link_is_not_followed() {
        let temp = tempfile::tempdir().unwrap();
        let (folder, other) = (temp.path().join("checkout"), temp.path().join("other"));
        for at in [folder.join("sub"), other.clone()] {
            std::fs::create_dir_all(&at).unwrap();
            write(at.join("c"), "base");
        }
        let checked = files(&folder, b"sub/c\0").unwrap();
        std::fs::remove_dir_all(folder.join("sub")).unwrap();
        std::os::unix::fs::symlink(&other, folder.join("sub")).unwrap();
        assert!(matches!(
            remove_files(&folder, &checked, &folder.join("held"), &mut 0).unwrap(),
            CheckoutOutcome::Kept
        ));
        assert_eq!(std::fs::read(other.join("c")).unwrap(), b"base");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn an_equal_file_from_elsewhere_is_given_back() {
        let temp = tempfile::tempdir().unwrap();
        let (folder, other) = (temp.path().join("checkout"), temp.path().join("other"));
        for at in [folder.join("sub"), other.clone()] {
            std::fs::create_dir_all(&at).unwrap();
            write(at.join("c"), "base");
        }
        let checked = files(&folder, b"sub/c\0").unwrap();
        std::fs::rename(folder.join("sub"), temp.path().join("saved")).unwrap();
        std::fs::rename(&other, folder.join("sub")).unwrap();
        assert!(matches!(
            remove_files(&folder, &checked, &folder.join("held"), &mut 0).unwrap(),
            CheckoutOutcome::Kept
        ));
        assert_eq!(std::fs::read(folder.join("sub/c")).unwrap(), b"base");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn a_file_that_takes_the_private_name_is_not_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let (folder, held) = (temp.path(), temp.path().join("held"));
        write(folder.join("a"), "base");
        let checked = files(folder, b"a\0").unwrap();
        write(&held, "late");
        assert!(remove_files(folder, &checked, &held, &mut 0).is_err());
        assert_eq!(std::fs::read(&held).unwrap(), b"late");
        assert_eq!(std::fs::read(folder.join("a")).unwrap(), b"base");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn a_file_open_for_writing_is_neither_checked_nor_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        write(folder.join("a"), "base");
        let checked = files(folder, b"a\0").unwrap();
        let reader = File::open(folder.join("a")).unwrap();
        let mut writer = File::options().write(true).open(folder.join("a")).unwrap();
        for refused in [
            files(folder, b"a\0").map(|_| ()),
            remove_files(folder, &checked, &folder.join("held"), &mut 0).map(|_| ()),
        ] {
            let error = refused.unwrap_err();
            assert_eq!(error.kind(), ErrorKind::ResourceBusy, "{error}");
            assert!(error.to_string().starts_with("a: "), "{error}");
        }
        std::io::Write::write_all(&mut writer, b"work").unwrap();
        assert_eq!(std::fs::read(folder.join("a")).unwrap(), b"work");
        drop(writer);
        write(folder.join("a"), "base");
        // Whoever only reads it loses nothing.
        assert!(matches!(
            remove_files(folder, &checked, &folder.join("held"), &mut 0).unwrap(),
            CheckoutOutcome::Removed
        ));
        drop(reader);
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_save_that_arrives_during_the_deletion_stays() {
        use std::os::fd::AsRawFd as _;
        use std::os::unix::fs::OpenOptionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let (path, held) = (temp.path().join("a"), temp.path().join("held"));
        for (by_name, taken) in [(true, false), (false, false), (false, true)] {
            write(&path, "base");
            // Stands for a writer that found the file by its old name and goes on later.
            let found = File::options()
                .read(true)
                .custom_flags(nix::libc::O_PATH)
                .open(&path)
                .unwrap();
            move_exclusive(&path, &held).unwrap();
            let (_, file) = state(&held).unwrap().unwrap();
            let file = file.unwrap();
            let late = if by_name {
                held.clone()
            } else {
                format!("/proc/self/fd/{}", found.as_raw_fd()).into()
            };
            let writer = std::thread::spawn(move || std::fs::write(late, "work"));
            while still_unwritten(&file) {
                std::thread::yield_now();
            }
            std::fs::remove_file(&held).unwrap();
            if taken {
                write(&held, "other");
            }
            let CheckoutOutcome::Recover(recover) = deleted(Some(file), &held, &path) else {
                panic!("lost a late writer");
            };
            recover.await.unwrap();
            writer.join().unwrap().unwrap();
            assert_eq!(std::fs::read(&path).unwrap(), b"work");
            assert_eq!(taken, held.exists());
            std::fs::remove_file(&path).unwrap();
        }
        assert_eq!(std::fs::read(&held).unwrap(), b"other");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn recovery_is_private_before_copying() {
        use std::os::unix::fs::PermissionsExt as _;

        let temp = tempfile::tempdir().unwrap();
        let held = temp.path().join("held");
        let copy = create_recovery(&held).unwrap();
        let mode = copy.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "created with mode {mode:o}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_broken_lease_discards_the_copy_before_publication() {
        use std::os::unix::fs::OpenOptionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let (path, held) = (temp.path().join("a"), temp.path().join("held"));
        write(&path, "first");
        let (mut file, _) = unwritten(&path).unwrap();
        let refused = File::options()
            .write(true)
            .custom_flags(nix::libc::O_NONBLOCK)
            .open(&path)
            .unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::WouldBlock);
        std::fs::remove_file(&path).unwrap();
        assert!(copy_beside(&mut file, &held).unwrap().is_none());
        assert!(!held.exists());
        assert!(!path.exists());
        keep_late_write(file, &held, &path).unwrap();
        assert_eq!(std::fs::read(path).unwrap(), b"first");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_permanent_lease_error_keeps_the_only_descriptor_reachable() {
        use std::os::unix::fs::OpenOptionsExt as _;
        let temp = tempfile::tempdir().unwrap();
        let (path, held) = (temp.path().join("a"), temp.path().join("held"));
        write(&path, "work");
        let file = File::options()
            .read(true)
            .custom_flags(nix::libc::O_PATH)
            .open(&path)
            .unwrap();
        let mut writer = File::options().append(true).open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(
            read_lease(&file).unwrap_err().raw_os_error(),
            Some(nix::libc::EBADF)
        );
        let error = keep_late_write(file, &held, &path).unwrap_err();
        assert_eq!(
            error.kind(),
            Error::from_raw_os_error(nix::libc::EBADF).kind()
        );
        std::io::Write::write_all(&mut writer, b" again").unwrap();
        drop(writer);
        let text = error.to_string();
        let (_, only) = text.split_once("is at ").unwrap();
        assert_eq!(std::fs::read(only).unwrap(), b"work again");
        assert!(!held.exists() && !path.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_save_that_cannot_be_copied_is_named_in_the_error() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("a");
        write(&path, "work");
        let file = File::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        let held = temp.path().join("gone/held");
        let error = keep_late_write(file, &held, &path).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound, "{error}");
        let text = error.to_string();
        let (_, only) = text.split_once("is at ").unwrap();
        assert_eq!(std::fs::read(only).unwrap(), b"work");
        assert!(!path.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_second_save_through_a_deleted_file_reaches_the_recovery_path() {
        let temp = tempfile::tempdir().unwrap();
        let (path, held) = (temp.path().join("a"), temp.path().join("held"));
        write(&path, "base");
        let file = File::open(&path).unwrap();
        let mut writer = File::options().append(true).open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::io::Write::write_all(&mut writer, b" work").unwrap();
        let (done, result) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let (held, path) = (&held, &path);
            scope.spawn(move || done.send(keep_late_write(file, held, path)).unwrap());
            let early = result.recv_timeout(std::time::Duration::from_millis(150));
            let published = path.exists() || held.exists();
            std::io::Write::write_all(&mut writer, b" again").unwrap();
            writer.sync_all().unwrap();
            drop(writer);
            assert_eq!(
                early.unwrap_err(),
                std::sync::mpsc::RecvTimeoutError::Timeout
            );
            assert!(!published);
            result
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap()
                .unwrap();
        });
        assert_eq!(std::fs::read(&path).unwrap(), b"base work again");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_file_systems_of_this_computer_let_a_file_go() {
        use nix::sys::statfs::{self as fs, FsType};
        for local in [fs::EXT4_SUPER_MAGIC, fs::BTRFS_SUPER_MAGIC, fs::TMPFS_MAGIC] {
            assert!(on_this_computer(local), "{local:?}");
        }
        // CIFS, SMB2, 9P and Ceph.
        let shared = [0xff53_4d42, 0xfe53_4d42, 0x0102_1997, 0x00c3_6400].map(FsType);
        for other in [
            fs::NFS_SUPER_MAGIC,
            fs::SMB_SUPER_MAGIC,
            fs::FUSE_SUPER_MAGIC,
        ] {
            assert!(!on_this_computer(other), "{other:?}");
        }
        assert!(!shared.into_iter().any(on_this_computer));
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn a_file_with_a_second_name_stays() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        write(folder.join("a"), "base");
        let checked = files(folder, b"a\0").unwrap();
        std::fs::hard_link(folder.join("a"), folder.join("b")).unwrap();
        let error = files(folder, b"a\0").unwrap_err();
        assert_eq!(error.to_string(), "a: The file has another name");
        assert!(remove_files(folder, &checked, &folder.join("held"), &mut 0).is_err());
        assert_eq!(std::fs::read(folder.join("a")).unwrap(), b"base");
    }

    #[test]
    fn a_file_whose_name_is_taken_again_stays_beside_the_new_one() {
        let temp = tempfile::tempdir().unwrap();
        let (held, path) = (temp.path().join("held"), temp.path().join("a"));
        write(&held, "work");
        write(&path, "newer");
        give_back(&held, &path).unwrap();
        assert_eq!(std::fs::read(&held).unwrap(), b"work");
        assert_eq!(std::fs::read(&path).unwrap(), b"newer");
        std::fs::remove_file(&path).unwrap();
        give_back(&held, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"work");
        assert!(!held.exists());
    }
}

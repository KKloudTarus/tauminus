// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Deletes the files of a checkout one by one, each only while it is as it was checked and
//! no program can still write to it.

use std::fs::File;
use std::io::{Error, ErrorKind, Read as _, Result};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tauminus_app::ports::{CheckoutFiles, DirIdentity};

use crate::move_local_exclusive;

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

/// `false` when a file is not as in `files`. It stays, and so do the ones after it. `deleted`
/// counts the ones before it, which are gone.
pub(super) fn remove_files(
    folder: &Path,
    files: &[(Vec<u8>, String)],
    held: &Path,
    deleted: &mut usize,
) -> Result<bool> {
    for (name, checked) in files {
        if !remove_file(folder, &place(folder, name)?, checked, held)
            .map_err(|error| named(name, &error))?
        {
            return Ok(false);
        }
        *deleted += 1;
    }
    Ok(true)
}

fn remove_file(folder: &Path, path: &Path, checked: &str, held: &Path) -> Result<bool> {
    let mut parents = path.ancestors().skip(1).take_while(|at| *at != folder);
    if !parents.all(|at| at.symlink_metadata().is_ok_and(|at| at.is_dir())) {
        return Ok(false);
    }
    // A write to the old name makes a new file from here on, which keeps the checkout.
    match move_local_exclusive(path, held) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
        renamed => renamed?,
    }
    let removed = delete_unchanged(held, checked);
    if !matches!(removed, Ok(true)) {
        give_back(held, path)?;
    }
    removed
}

fn delete_unchanged(held: &Path, checked: &str) -> Result<bool> {
    // The open file keeps writers away until its name is gone.
    match state(held)? {
        Some((now, file)) if now == checked && file.as_ref().is_none_or(still_unwritten) => {
            std::fs::remove_file(held).map(|()| true)
        }
        _ => Ok(false),
    }
}

fn named(name: &[u8], error: &Error) -> Error {
    let name = String::from_utf8_lossy(name);
    Error::new(error.kind(), format!("{name}: {error}"))
}

/// Opens a file to read it, unless a program has it open or mapped for writing. One that opens
/// it for writing afterwards waits on Linux and fails on Windows while this file is open.
#[cfg(target_os = "linux")]
#[expect(unsafe_code, reason = "nix has no binding for leases")]
pub(super) fn unwritten(path: &Path) -> Result<(File, DirIdentity)> {
    use nix::libc::{EAGAIN, F_RDLCK, F_SETLEASE, SIGURG, c_int, fcntl};
    use nix::sys::statfs::{FUSE_SUPER_MAGIC, fstatfs};
    use std::os::fd::AsRawFd as _;
    // Not in libc.
    const F_SETSIG: c_int = 10;

    let opened = super::open_pinned_file(path)?;
    // Another machine can write below such a mount, and a lease knows only the writers here.
    if fstatfs(&opened.0)?.filesystem_type() == FUSE_SUPER_MAGIC {
        return Err(Error::new(ErrorKind::Unsupported, UNKNOWN));
    }
    let fd = opened.0.as_raw_fd();
    // The system announces a waiting writer by SIGIO, which would end this process. Nothing
    // happens on SIGURG.
    // SAFETY: the descriptor is open, and both calls take plain numbers.
    if unsafe {
        fcntl(fd, F_SETSIG, SIGURG) == 0 && fcntl(fd, F_SETLEASE, c_int::from(F_RDLCK)) == 0
    } {
        return Ok(opened);
    }
    let error = Error::last_os_error();
    Err(if error.raw_os_error() == Some(EAGAIN) {
        written()
    } else {
        Error::new(ErrorKind::Unsupported, format!("{UNKNOWN} ({error})"))
    })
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
#[expect(unsafe_code, reason = "nix has no binding for leases")]
fn still_unwritten(file: &File) -> bool {
    use nix::libc::{F_GETLEASE, F_RDLCK, c_int, fcntl};
    use std::os::fd::AsRawFd as _;
    // SAFETY: the descriptor is open, and the call takes no pointer.
    unsafe { fcntl(file.as_raw_fd(), F_GETLEASE) == c_int::from(F_RDLCK) }
}

#[cfg(not(target_os = "linux"))]
fn still_unwritten(_: &File) -> bool {
    true
}

/// When the old name is taken again, both files stay.
fn give_back(held: &Path, path: &Path) -> Result<()> {
    match move_local_exclusive(held, path) {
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
            std::fs::write(folder.join(name), "base").unwrap();
        }
        let checked = files(&folder, b"a\0b\0gone\0sub\0sub/c\0").unwrap();
        assert_eq!(checked.len(), 3);
        let held = folder.join("held");
        std::fs::write(folder.join("b"), "work").unwrap();
        let mut deleted = 0;
        assert!(!remove_files(&folder, &checked, &held, &mut deleted).unwrap());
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
        assert!(remove_files(&folder, &rest, &held, &mut 0).unwrap());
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
            std::fs::write(at.join("c"), "base").unwrap();
        }
        let checked = files(&folder, b"sub/c\0").unwrap();
        std::fs::remove_dir_all(folder.join("sub")).unwrap();
        std::os::unix::fs::symlink(&other, folder.join("sub")).unwrap();
        assert!(!remove_files(&folder, &checked, &folder.join("held"), &mut 0).unwrap());
        assert_eq!(std::fs::read(other.join("c")).unwrap(), b"base");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn an_equal_file_from_elsewhere_is_given_back() {
        let temp = tempfile::tempdir().unwrap();
        let (folder, other) = (temp.path().join("checkout"), temp.path().join("other"));
        for at in [folder.join("sub"), other.clone()] {
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join("c"), "base").unwrap();
        }
        let checked = files(&folder, b"sub/c\0").unwrap();
        std::fs::rename(folder.join("sub"), temp.path().join("saved")).unwrap();
        std::fs::rename(&other, folder.join("sub")).unwrap();
        assert!(!remove_files(&folder, &checked, &folder.join("held"), &mut 0).unwrap());
        assert_eq!(std::fs::read(folder.join("sub/c")).unwrap(), b"base");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn a_file_that_takes_the_private_name_is_not_replaced() {
        let temp = tempfile::tempdir().unwrap();
        let (folder, held) = (temp.path(), temp.path().join("held"));
        std::fs::write(folder.join("a"), "base").unwrap();
        let checked = files(folder, b"a\0").unwrap();
        std::fs::write(&held, "late").unwrap();
        assert!(remove_files(folder, &checked, &held, &mut 0).is_err());
        assert_eq!(std::fs::read(&held).unwrap(), b"late");
        assert_eq!(std::fs::read(folder.join("a")).unwrap(), b"base");
    }

    #[test]
    #[cfg_attr(target_os = "macos", ignore = "macOS keeps every checkout")]
    fn a_file_open_for_writing_is_neither_checked_nor_deleted() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path();
        std::fs::write(folder.join("a"), "base").unwrap();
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
        std::fs::write(folder.join("a"), "base").unwrap();
        // Whoever only reads it loses nothing.
        assert!(remove_files(folder, &checked, &folder.join("held"), &mut 0).unwrap());
        drop(reader);
        assert_eq!(std::fs::read_dir(folder).unwrap().count(), 0);
    }

    #[test]
    fn a_file_whose_name_is_taken_again_stays_beside_the_new_one() {
        let temp = tempfile::tempdir().unwrap();
        let (held, path) = (temp.path().join("held"), temp.path().join("a"));
        std::fs::write(&held, "work").unwrap();
        std::fs::write(&path, "newer").unwrap();
        give_back(&held, &path).unwrap();
        assert_eq!(std::fs::read(&held).unwrap(), b"work");
        assert_eq!(std::fs::read(&path).unwrap(), b"newer");
        std::fs::remove_file(&path).unwrap();
        give_back(&held, &path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"work");
        assert!(!held.exists());
    }
}

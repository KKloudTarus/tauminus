// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Deletes the files of a checkout one by one, each only while it is as it was checked.

use std::io::{Error, ErrorKind, Read as _, Result};
use std::path::{Component, Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tauminus_app::ports::CheckoutFiles;

pub(super) fn files(folder: &Path, listed: &[u8]) -> Result<CheckoutFiles> {
    let mut files = Vec::new();
    for name in listed.split(|byte| *byte == 0) {
        if !name.is_empty()
            && let Some(state) = state(&place(folder, name)?)?
        {
            files.push((name.to_vec(), state));
        }
    }
    Ok(files)
}

/// `false` when a file is not as in `files`. It stays, and so do the ones after it.
pub(super) fn remove_files(
    folder: &Path,
    files: &[(Vec<u8>, String)],
    held: &Path,
) -> Result<bool> {
    for (name, checked) in files {
        let path = place(folder, name)?;
        let mut parents = path.ancestors().skip(1).take_while(|at| *at != folder);
        if !parents.all(|at| at.symlink_metadata().is_ok_and(|at| at.is_dir())) {
            return Ok(false);
        }
        // A write to the old name makes a new file from here on, which keeps the checkout.
        match std::fs::rename(&path, held) {
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(false),
            renamed => renamed?,
        }
        let removed = match state(held) {
            Ok(Some(now)) if now == *checked => std::fs::remove_file(held).map(|()| true),
            other => other.map(|_| false),
        };
        if !matches!(removed, Ok(true)) {
            give_back(held, &path)?;
            return removed;
        }
    }
    Ok(true)
}

/// When the old name is taken again, both files stay.
fn give_back(held: &Path, path: &Path) -> Result<()> {
    if std::fs::hard_link(held, path).is_ok() {
        return std::fs::remove_file(held);
    }
    // Folders and some file systems have no hard links.
    if path.symlink_metadata().is_err() {
        return std::fs::rename(held, path);
    }
    Ok(())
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

/// `None` for a folder, such as a submodule's, and for a name nothing has.
fn state(path: &Path) -> Result<Option<String>> {
    use std::fmt::Write as _;

    let metadata = match path.symlink_metadata() {
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        metadata => metadata?,
    };
    let mut hash = Sha256::new();
    if metadata.is_dir() {
        return Ok(None);
    } else if metadata.is_symlink() {
        hash.update(b"link");
        hash.update(std::fs::read_link(path)?.as_os_str().as_encoded_bytes());
    } else if metadata.is_file() {
        hash.update(b"file");
        #[cfg(unix)]
        hash.update(std::os::unix::fs::MetadataExt::mode(&metadata).to_le_bytes());
        let (mut file, _) = super::open_pinned_file(path)?;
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
    Ok(Some(digest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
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
        assert!(!remove_files(&folder, &checked, &held).unwrap());
        assert!(!folder.join("a").exists() && !held.exists());
        assert_eq!(std::fs::read(folder.join("b")).unwrap(), b"work");
        assert_eq!(std::fs::read(folder.join("sub/c")).unwrap(), b"base");

        let rest = files(&folder, b"b\0sub/c\0").unwrap();
        assert!(remove_files(&folder, &rest, &held).unwrap());
        assert_eq!(std::fs::read_dir(folder.join("sub")).unwrap().count(), 0);
        assert!(files(&folder, b"../outside\0").is_err());
    }

    #[cfg(unix)]
    #[test]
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
        assert!(!remove_files(&folder, &checked, &folder.join("held")).unwrap());
        assert_eq!(std::fs::read(other.join("c")).unwrap(), b"base");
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

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The link in `~/.local/bin`. A file or link there that is not ours stays.

use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{Added, UserShells};

pub(super) struct LocalBin {
    folder: PathBuf,
    /// The `PATH` the app sees.
    path: Option<OsString>,
}

impl LocalBin {
    pub(super) fn new(home: &Path, path: Option<OsString>) -> Self {
        Self {
            folder: home.join(".local/bin"),
            path,
        }
    }

    fn link(&self) -> PathBuf {
        self.folder.join(super::NAME)
    }

    /// Whether our own link to `copy` is there.
    fn is_ours(&self, copy: &Path) -> bool {
        fs::read_link(self.link()).is_ok_and(|to| to == copy)
    }

    fn failed(&self, error: &io::Error) -> String {
        format!("{}: {error}.", self.link().display())
    }
}

impl UserShells for LocalBin {
    fn finds(&self, copy: &Path) -> Result<bool, String> {
        Ok(self.is_ours(copy))
    }

    fn add(&self, copy: &Path) -> Result<Option<Added>, String> {
        fs::create_dir_all(&self.folder).map_err(|error| self.failed(&error))?;
        // Making a link never replaces what is there.
        match std::os::unix::fs::symlink(copy, self.link()) {
            Ok(()) => Ok(None),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if self.is_ours(copy) {
                    Ok(None)
                } else {
                    Err(format!(
                        "{} is already there and is not Tauminus's. Move it and try again.",
                        self.link().display()
                    ))
                }
            }
            Err(error) => Err(self.failed(&error)),
        }
    }

    // The link says itself whether it is ours, so nothing is recorded.
    fn remove(&self, copy: &Path, _entry: Option<&str>, _made: bool) -> Result<(), String> {
        if !self.is_ours(copy) {
            return Ok(());
        }
        fs::remove_file(self.link()).map_err(|error| self.failed(&error))
    }

    fn warning(&self) -> Option<String> {
        let listed = self
            .path
            .as_ref()
            .is_some_and(|path| std::env::split_paths(path).any(|one| one == self.folder));
        (!listed).then(|| {
            format!(
                "Add {} to your PATH if your shell does not find tauminus.",
                self.folder.display()
            )
        })
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    #[test]
    fn a_file_or_link_that_is_not_ours_stays() {
        let home = tempfile::tempdir().unwrap();
        let bin = LocalBin::new(home.path(), None);
        let copy = home.path().join("data/bin/tauminus");
        let link = home.path().join(".local/bin/tauminus");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        fs::write(&link, "someone else's").unwrap();
        assert_eq!(bin.finds(&copy), Ok(false));
        assert!(bin.add(&copy).unwrap_err().contains("not Tauminus's"));
        bin.remove(&copy, None, false).unwrap();
        assert_eq!(fs::read_to_string(&link).unwrap(), "someone else's");
        fs::remove_file(&link).unwrap();
        symlink("/usr/bin/true", &link).unwrap();
        assert!(bin.add(&copy).is_err());
        bin.remove(&copy, None, false).unwrap();
        assert_eq!(fs::read_link(&link).unwrap(), Path::new("/usr/bin/true"));
    }

    #[test]
    fn our_link_is_made_once_and_removed() {
        let home = tempfile::tempdir().unwrap();
        let folder = home.path().join(".local/bin");
        let copy = home.path().join("data/bin/tauminus");
        let bin = LocalBin::new(home.path(), Some(folder.clone().into_os_string()));
        bin.add(&copy).unwrap();
        bin.add(&copy).unwrap();
        assert_eq!(bin.finds(&copy), Ok(true));
        assert_eq!(fs::read_link(folder.join("tauminus")).unwrap(), copy);
        assert_eq!(bin.warning(), None);
        bin.remove(&copy, None, false).unwrap();
        bin.remove(&copy, None, false).unwrap();
        assert!(fs::symlink_metadata(folder.join("tauminus")).is_err());
        for path in [None, Some(OsString::from("/usr/bin:/bin"))] {
            let warning = LocalBin::new(home.path(), path).warning().unwrap();
            assert!(warning.contains(".local/bin"), "{warning}");
        }
    }
}

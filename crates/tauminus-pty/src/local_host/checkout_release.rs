// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Removes a checkout that Git has emptied of the files it checked out. Only the
//! `.git` link and empty folders are removed here, never a file someone wrote:
//! `rmdir` fails on a folder that holds anything, so an entry that arrives at any
//! moment keeps the folder.
//!
//! Complexity: one listing of the checkout folder, which holds only `.git` when
//! it is removed (O(1) entries read before the first unexpected one), and one
//! recursive removal of the administrative folder, O(a) in its entries.

use super::{ExecError, inspect_file, verify_pins};
use std::fs;
use std::path::Path;
use tauminus_app::ports::{CheckoutRelease, EmptiedCheckout, PathPin, PinnedFile, sha256_hex};

fn changed() -> ExecError {
    ExecError::ScopeChanged("the created checkout changed".into())
}

/// The link as recorded: the same file, with the bytes its pin names.
fn recorded_link(link: &Path, pins: &[PathPin]) -> Result<PinnedFile, ExecError> {
    let path = link.to_str().ok_or_else(changed)?;
    let file = inspect_file(path)?.ok_or_else(changed)?;
    let digest = sha256_hex(&file.bytes);
    let pinned = pins.iter().any(|pin| {
        matches!(pin, PathPin::FileSnapshot { path: pinned, id, sha256 }
            if pinned == path && *id == file.id && *sha256 == digest)
    });
    if pinned { Ok(file) } else { Err(changed()) }
}

/// Whether `dir` is a real folder whose only entry is `.git`. O(1) entries read past
/// the first one that is not `.git`.
fn holds_only_link(dir: &Path) -> bool {
    if !fs::symlink_metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return false;
    }
    fs::read_dir(dir).is_ok_and(|mut entries| {
        entries.all(|entry| entry.is_ok_and(|entry| entry.file_name() == ".git"))
    })
}

/// Put the link back as it was, as a new file, never over one that arrived.
fn restore_link(link: &Path, bytes: &[u8]) {
    use std::io::Write as _;
    if let Ok(mut file) = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(link)
    {
        let _ = file.write_all(bytes).and_then(|()| file.sync_all());
    }
}

/// See [`tauminus_app::ports::BoundHostExec::release_emptied_checkout`].
pub(super) fn release(request: &EmptiedCheckout) -> Result<CheckoutRelease, ExecError> {
    let checkout = Path::new(&request.checkout);
    let link_path = checkout.join(".git");
    let link = recorded_link(&link_path, &request.checkout_pins)?;
    verify_pins(&request.checkout_pins)?;
    verify_pins(&request.admin_pins)?;
    if !holds_only_link(checkout) {
        return Ok(CheckoutRelease::FolderKept);
    }
    fs::remove_file(&link_path).map_err(|_| changed())?;
    // An entry that arrived after the listing makes this fail: the link goes back.
    if fs::remove_dir(checkout).is_err() {
        restore_link(&link_path, &link.bytes);
        return Ok(CheckoutRelease::FolderKept);
    }
    // The registration: only the administrative folder recorded with its back-link to the
    // folder just removed, and never through a symbolic link.
    let admin = Path::new(&request.admin);
    if verify_pins(&request.admin_pins).is_err()
        || !fs::symlink_metadata(admin).is_ok_and(|meta| meta.is_dir())
        || fs::remove_dir_all(admin).is_err()
    {
        return Ok(CheckoutRelease::RegistrationKept);
    }
    Ok(CheckoutRelease::Released)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local_host::{directory_pin, git_snapshot::GitSnapshotDir};

    struct Fixture {
        _scratch: GitSnapshotDir,
        checkout: std::path::PathBuf,
        admin: std::path::PathBuf,
    }

    fn snapshot(path: &Path) -> PathPin {
        let file = inspect_file(path.to_str().unwrap()).unwrap().unwrap();
        PathPin::FileSnapshot {
            path: path.to_str().unwrap().to_owned(),
            id: file.id,
            sha256: sha256_hex(&file.bytes),
        }
    }

    fn dir(path: &Path) -> PathPin {
        PathPin::Dir {
            path: path.to_str().unwrap().to_owned(),
            id: directory_pin(path).unwrap(),
        }
    }

    impl Fixture {
        fn new(tag: &str) -> Self {
            let scratch = GitSnapshotDir::create_at(&std::env::temp_dir(), tag).unwrap();
            let checkout = scratch.path().join("checkout");
            let admin = scratch.path().join("common/worktrees/checkout");
            fs::create_dir_all(&checkout).unwrap();
            fs::create_dir_all(admin.join("logs")).unwrap();
            fs::write(
                checkout.join(".git"),
                format!("gitdir: {}\n", admin.display()),
            )
            .unwrap();
            fs::write(
                admin.join("gitdir"),
                format!("{}\n", checkout.join(".git").display()),
            )
            .unwrap();
            fs::write(admin.join("HEAD"), b"ref: refs/heads/task/x\n").unwrap();
            Self {
                _scratch: scratch,
                checkout,
                admin,
            }
        }

        fn request(&self) -> EmptiedCheckout {
            EmptiedCheckout {
                checkout: self.checkout.to_str().unwrap().to_owned(),
                checkout_pins: vec![dir(&self.checkout), snapshot(&self.checkout.join(".git"))],
                admin: self.admin.to_str().unwrap().to_owned(),
                admin_pins: vec![dir(&self.admin), snapshot(&self.admin.join("gitdir"))],
            }
        }
    }

    #[test]
    fn an_emptied_checkout_and_its_registration_are_removed() {
        let f = Fixture::new("tm-release-test");
        assert_eq!(release(&f.request()), Ok(CheckoutRelease::Released));
        assert!(!f.checkout.exists());
        assert!(!f.admin.exists());
        assert!(
            f.admin.parent().unwrap().is_dir(),
            "other registrations stay"
        );
    }

    #[test]
    fn any_other_entry_keeps_the_folder_and_its_link() {
        let f = Fixture::new("tm-release-test");
        let request = f.request();
        let link = fs::read(f.checkout.join(".git")).unwrap();
        for name in ["ignored.txt", "nested"] {
            let entry = f.checkout.join(name);
            if name == "nested" {
                fs::create_dir(&entry).unwrap();
            } else {
                fs::write(&entry, b"independent\n").unwrap();
            }
            assert_eq!(release(&request), Ok(CheckoutRelease::FolderKept));
            assert_eq!(fs::read(f.checkout.join(".git")).unwrap(), link);
            assert!(entry.exists());
            assert!(f.admin.join("HEAD").exists());
            if name == "nested" {
                fs::remove_dir(&entry).unwrap();
            } else {
                fs::remove_file(&entry).unwrap();
            }
        }
    }

    #[test]
    fn a_changed_link_or_registration_changes_nothing() {
        let f = Fixture::new("tm-release-test");
        let request = f.request();
        fs::write(f.checkout.join(".git"), b"gitdir: /elsewhere\n").unwrap();
        assert!(release(&request).is_err());
        assert!(f.checkout.join(".git").exists());
        let f = Fixture::new("tm-release-test");
        let request = f.request();
        fs::write(f.admin.join("gitdir"), b"/elsewhere/.git\n").unwrap();
        assert!(release(&request).is_err());
        assert!(f.checkout.join(".git").exists());
        assert!(f.admin.join("HEAD").exists());
    }

    #[test]
    fn a_folder_that_gains_an_entry_before_rmdir_keeps_its_link() {
        let f = Fixture::new("tm-release-test");
        let link = fs::read(f.checkout.join(".git")).unwrap();
        // The step after the listing: the link is gone and a file arrives before `rmdir`.
        fs::remove_file(f.checkout.join(".git")).unwrap();
        fs::write(f.checkout.join("late.txt"), b"independent\n").unwrap();
        assert!(fs::remove_dir(&f.checkout).is_err());
        restore_link(&f.checkout.join(".git"), &link);
        assert_eq!(fs::read(f.checkout.join(".git")).unwrap(), link);
        assert_eq!(
            fs::read(f.checkout.join("late.txt")).unwrap(),
            b"independent\n"
        );
        // A link that arrived first is never replaced.
        restore_link(&f.checkout.join(".git"), b"gitdir: /other\n");
        assert_eq!(fs::read(f.checkout.join(".git")).unwrap(), link);
    }
}

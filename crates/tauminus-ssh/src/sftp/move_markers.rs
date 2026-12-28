// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Each request owns an immutable receipt and holds its own lock until its
//! remote cleanup ends. A new Replace skips live requests without waiting.

use std::{
    collections::VecDeque,
    fs::File,
    io::Write,
    path::{Path, PathBuf},
};

use data_encoding::HEXLOWER;
use tauminus_app::ports::{SftpError, SftpMoveMarkers};

#[derive(Debug)]
pub(super) struct Store {
    directory: PathBuf,
    state: PathBuf,
    scope: [String; 3],
}

#[derive(Debug)]
pub(super) struct Abandoned {
    entries: VecDeque<PathBuf>,
    scope: [String; 3],
}

#[derive(Debug)]
pub(super) struct Receipt {
    path: PathBuf,
    _lease: File,
    pub(super) request: [String; 2],
}

fn token(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|byte| byte.is_ascii_hexdigit())
}

impl Store {
    pub(super) fn new(context: &SftpMoveMarkers, parent: &str) -> Self {
        let endpoint = format!("{}:{}{}", context.host.len(), context.host, context.login);
        let name = super::transfer::copy_record_name(&endpoint, parent);
        Self {
            directory: context
                .state
                .join("sftp-move-requests")
                .join(format!("{name}.move-requests")),
            state: context.state.clone(),
            scope: [context.host.clone(), context.login.clone(), parent.into()],
        }
    }

    /// This must finish before sending any remote request that can OPEN the
    /// marker. A crash during receipt creation therefore owns no remote file.
    pub(super) async fn remember(&self, marker: &str, nonce: &str) -> Result<Receipt, SftpError> {
        let directory = self.directory.clone();
        let state = self.state.clone();
        let scope = self.scope.clone();
        let request = [marker.to_owned(), nonce.to_owned()];
        tokio::task::spawn_blocking(move || {
            if !request[0]
                .strip_prefix(".tauminus-move-v2-")
                .is_some_and(token)
                || !token(&request[1])
            {
                return Err(std::io::Error::other("invalid marker ownership"));
            }
            let directory = std::path::absolute(directory)?;
            let state = std::path::absolute(state)?;
            std::fs::create_dir_all(&directory)?;
            let path = directory.join(&request[0]);
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&path)?;
            let setup = (|| {
                file.lock()?;
                let mut text = String::from("tauminus-move-request 1\n");
                for field in &scope {
                    text.push_str(&HEXLOWER.encode(field.as_bytes()));
                    text.push('\n');
                }
                text.push_str(&request[1]);
                text.push('\n');
                file.write_all(text.as_bytes())?;
                file.sync_all()?;
                sync_receipt_directories(
                    &directory,
                    &state,
                    may_create_in,
                    tauminus_pty::transfer_recovery::sync_directory,
                )
            })();
            if let Err(error) = setup {
                // No OPEN is issued until this method returns a receipt.
                // Retain the lease while removing our failed local setup.
                let removed = std::fs::remove_file(&path);
                drop(file);
                if let Err(remove) = removed
                    && remove.kind() != std::io::ErrorKind::NotFound
                {
                    return Err(remove);
                }
                return Err(error);
            }
            Ok(Receipt {
                path,
                _lease: file,
                request,
            })
        })
        .await
        .map_err(std::io::Error::other)?
        .map_err(SftpError::from)
    }

    /// Only locally recorded, inactive requests from this exact host, login
    /// and folder are candidates. Missing remote markers keep their receipts:
    /// an OPEN cancelled before its reply may still create a marker later.
    pub(super) async fn abandoned(&self) -> Result<Abandoned, SftpError> {
        let directory = self.directory.clone();
        let entries = tokio::task::spawn_blocking(move || -> std::io::Result<VecDeque<PathBuf>> {
            let listing = match std::fs::read_dir(&directory) {
                Ok(listing) => listing,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Ok(VecDeque::new());
                }
                Err(error) => return Err(error),
            };
            let mut names = Vec::new();
            for entry in listing {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if name.strip_prefix(".tauminus-move-v2-").is_some_and(token) {
                    names.push(name.to_owned());
                }
            }
            names.sort_unstable();
            Ok(names.into_iter().map(|name| directory.join(name)).collect())
        })
        .await
        .map_err(std::io::Error::other)??;
        Ok(Abandoned {
            entries,
            scope: self.scope.clone(),
        })
    }
}

/// Syncs every folder that may hold an entry this app made and never synced:
/// those of the receipt up to the state folder, and above it each one this user
/// can create in. That a folder exists proves nothing, since a failed setup or
/// another transfer may have made it. An ancestor this user cannot change holds
/// no such entry and is not opened, so it needs no permission to be listed.
fn sync_receipt_directories(
    directory: &Path,
    state: &Path,
    may_create_in: impl Fn(&Path) -> bool,
    mut sync: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    for folder in directory.ancestors() {
        if !folder.starts_with(state) && !may_create_in(folder) {
            break;
        }
        sync(folder)?;
    }
    Ok(())
}

#[cfg(unix)]
fn may_create_in(folder: &Path) -> bool {
    use nix::unistd::{AccessFlags, access};
    access(folder, AccessFlags::W_OK | AccessFlags::X_OK).is_ok()
}

/// Folders are not synced here, see `sync_directory`.
#[cfg(not(unix))]
fn may_create_in(_: &Path) -> bool {
    false
}

impl Abandoned {
    /// The next inactive receipts, at most eight, with their locks held. An
    /// empty batch means that every candidate has been looked at once.
    pub(super) async fn next_batch(&mut self) -> Result<Vec<Receipt>, SftpError> {
        let mut entries = std::mem::take(&mut self.entries);
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let scope = self.scope.clone();
        let (entries, receipts) = tokio::task::spawn_blocking(move || {
            use std::io::{Read as _, Seek as _};
            let mut receipts = Vec::new();
            while let Some(path) = entries.pop_front() {
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("validated receipt name")
                    .to_owned();
                let kind = match std::fs::symlink_metadata(&path) {
                    Ok(meta) => meta.file_type(),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                if !kind.is_file() {
                    continue;
                }
                let mut file = match std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                {
                    Ok(file) => file,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                };
                match file.try_lock() {
                    Ok(()) => {}
                    Err(std::fs::TryLockError::WouldBlock) => continue,
                    Err(std::fs::TryLockError::Error(error)) => return Err(error),
                }
                if file.metadata()?.len() > 16 * 1024 {
                    continue;
                }
                file.rewind()?;
                let mut text = String::new();
                file.read_to_string(&mut text)?;
                let mut expected = String::from("tauminus-move-request 1\n");
                for field in &scope {
                    expected.push_str(&HEXLOWER.encode(field.as_bytes()));
                    expected.push('\n');
                }
                let Some(nonce) = text
                    .strip_prefix(&expected)
                    .and_then(|value| value.strip_suffix('\n'))
                else {
                    continue;
                };
                if !token(nonce) {
                    continue;
                }
                receipts.push(Receipt {
                    path,
                    _lease: file,
                    request: [name, nonce.into()],
                });
                if receipts.len() == 8 {
                    break;
                }
            }
            Ok::<_, std::io::Error>((entries, receipts))
        })
        .await
        .map_err(std::io::Error::other)??;
        self.entries = entries;
        Ok(receipts)
    }
}

impl Receipt {
    pub(super) async fn retire_observed(&self) {
        let _ = tokio::fs::remove_file(&self.path).await;
    }

    /// Call only after an observed remote marker was removed. An absent marker
    /// is insufficient evidence that an old SFTP OPEN cannot still finish.
    pub(super) async fn retire(self) {
        let path = self.path.clone();
        drop(self);
        let _ = tokio::fs::remove_file(path).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    async fn failed_directory_setup() -> (bool, bool, bool, bool) {
        use rand::RngExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let context = SftpMoveMarkers {
            state: std::env::temp_dir().join(format!(
                "tauminus-failed-marker-setup-{:032x}",
                rand::rng().random::<u128>()
            )),
            host: "host".into(),
            login: "login".into(),
        };
        let root = context.state.join("sftp-move-requests");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o300)).unwrap();
        let store = Store::new(&context, "/folder");
        let first = ".tauminus-move-v2-11111111111111111111111111111111";
        let second = ".tauminus-move-v2-22222222222222222222222222222222";
        let a = store
            .remember(first, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
            .await;
        let b = store
            .remember(second, "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .await;
        let failed = (a.is_err(), b.is_err());
        drop((a, b));
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
        let left = (
            store.directory.join(first).exists(),
            store.directory.join(second).exists(),
        );
        std::fs::remove_dir_all(&context.state).unwrap();
        (failed.0, failed.1, left.0, left.1)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_directory_sync_leaves_no_receipt_before_remote_open() {
        let (first_failed, _, first_left, _) = failed_directory_setup().await;
        assert!(first_failed, "the receipt directory could not be flushed");
        assert!(
            !first_left,
            "setup failed before any remote OPEN, so there is no marker to own"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_failed_directory_setup_is_not_trusted_on_the_next_request() {
        let (first_failed, second_failed, _, _) = failed_directory_setup().await;
        assert!(first_failed);
        assert!(
            second_failed,
            "an existing directory from failed setup is not a durable boundary"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_existing_state_beneath_an_execute_only_parent_can_record_a_marker() {
        use rand::RngExt as _;
        use std::os::unix::fs::PermissionsExt as _;
        let base = std::env::temp_dir().join(format!(
            "tauminus-marker-parent-{:032x}",
            rand::rng().random::<u128>()
        ));
        let parent = base.join("execute-only");
        let context = SftpMoveMarkers {
            state: parent.join("state"),
            host: "host".into(),
            login: "login".into(),
        };
        std::fs::create_dir_all(&context.state).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o111)).unwrap();
        let result = Store::new(&context, "/folder")
            .remember(
                ".tauminus-move-v2-0123456789abcdef0123456789abcdef",
                "fedcba9876543210fedcba9876543210",
            )
            .await;
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert!(
            result.is_ok(),
            "an unchanged ancestor needs no listing permission: {result:?}"
        );
        drop(result);
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn directory_sync_reaches_each_entry_of_ours_and_stops_where_we_cannot_create() {
        let boundary = std::env::temp_dir().join("own-folder");
        let state = boundary.join("new-state");
        let directory = state.join("markers/scope");
        let mut synced = Vec::new();
        let ours = |path: &Path| path == boundary;
        sync_receipt_directories(&directory, &state, ours, |path| {
            synced.push(path.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            synced,
            [
                directory,
                boundary.join("new-state/markers"),
                state,
                boundary
            ]
        );
    }

    #[test]
    fn a_parent_sync_failure_cannot_confirm_the_receipt_directory() {
        let base = std::env::temp_dir();
        let directory = base.join("state/markers/scope");
        let mut reached_parent = false;
        let state = base.join("state");
        let result = sync_receipt_directories(
            &directory,
            &state,
            |_| true,
            |path| {
                if path == base {
                    reached_parent = true;
                    return Err(std::io::ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
        );
        assert!(reached_parent);
        assert_eq!(
            result.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn abandoned_receipts_do_not_exhaust_descriptors() {
        use rand::RngExt as _;
        if std::env::var_os("TAUMINUS_RECEIPT_FD_CHILD").is_none() {
            let status = std::process::Command::new("sh")
                .args(["-c", "ulimit -n 128; exec \"$@\"", "receipt-test"])
                .arg(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "sftp::move_markers::tests::abandoned_receipts_do_not_exhaust_descriptors",
                    "--nocapture",
                ])
                .env("TAUMINUS_RECEIPT_FD_CHILD", "1")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let context = SftpMoveMarkers {
            state: std::env::temp_dir().join(format!(
                "tauminus-receipts-{:032x}",
                rand::rng().random::<u128>()
            )),
            host: "host".into(),
            login: "login".into(),
        };
        let store = Store::new(&context, "/folder");
        assert_eq!(
            store.directory.parent(),
            Some(context.state.join("sftp-move-requests").as_path())
        );
        for index in 0..160 {
            drop(
                store
                    .remember(
                        &format!(".tauminus-move-v2-{index:032x}"),
                        &format!("{:032x}", index + 1),
                    )
                    .await
                    .unwrap(),
            );
        }
        let mut abandoned = store.abandoned().await.unwrap();
        let mut count = 0;
        loop {
            let batch = abandoned.next_batch().await.unwrap();
            assert!(batch.len() <= 8);
            if batch.is_empty() {
                break;
            }
            count += batch.len();
            // Keep every receipt on disk to model absent, potentially late markers.
            drop(batch);
        }
        assert_eq!(
            count, 160,
            "later requests must not be starved by early absent markers"
        );
        drop(abandoned);
        std::fs::remove_dir_all(context.state).unwrap();
    }

    #[tokio::test]
    async fn one_cleanup_reaches_every_receipt_past_live_requests() {
        use rand::RngExt as _;
        let context = SftpMoveMarkers {
            state: std::env::temp_dir().join(format!(
                "tauminus-fair-receipts-{:032x}",
                rand::rng().random::<u128>()
            )),
            host: "host".into(),
            login: "login".into(),
        };
        let store = Store::new(&context, "/folder");
        let mut live = Vec::new();
        for index in 0..73 {
            let receipt = store
                .remember(
                    &format!(".tauminus-move-v2-{index:032x}"),
                    &format!("{:032x}", index + 1),
                )
                .await
                .unwrap();
            // More requests in progress than one batch come first.
            if index < 33 {
                live.push(receipt);
            }
        }
        let mut abandoned = store.abandoned().await.unwrap();
        let mut visited = Vec::new();
        loop {
            let batch = abandoned.next_batch().await.unwrap();
            assert!(batch.len() <= 8);
            if batch.is_empty() {
                break;
            }
            // No remote marker appeared. Keep each receipt for a possible late OPEN.
            visited.extend(batch.iter().map(|receipt| receipt.request[0].clone()));
        }
        let expected: Vec<_> = (33..73)
            .map(|index| format!(".tauminus-move-v2-{index:032x}"))
            .collect();
        assert_eq!(
            visited, expected,
            "one Replace reaches every inactive request"
        );
        drop(live);
        std::fs::remove_dir_all(context.state).unwrap();
    }

    #[tokio::test]
    async fn live_requests_are_skipped_and_abandoned_receipts_keep_their_scope() {
        use rand::RngExt as _;
        let state = std::env::temp_dir().join(format!(
            "tauminus-move-requests-{:032x}",
            rand::rng().random::<u128>()
        ));
        let mut context = SftpMoveMarkers {
            state: state.clone(),
            host: "host".into(),
            login: "login".into(),
        };
        let store = Store::new(&context, "/folder");
        let marker = ".tauminus-move-v2-0123456789abcdef0123456789abcdef";
        let live = store
            .remember(marker, "fedcba9876543210fedcba9876543210")
            .await
            .unwrap();
        assert!(
            store
                .abandoned()
                .await
                .unwrap()
                .next_batch()
                .await
                .unwrap()
                .is_empty()
        );
        let other = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            store.remember(
                ".tauminus-move-v2-abcdef0123456789abcdef0123456789",
                "0123456789abcdef0123456789abcdef",
            ),
        )
        .await
        .expect("a live request cannot block another phase")
        .unwrap();
        other.retire().await;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(
                std::fs::metadata(&live.path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(live);
        context.login = "another-login".into();
        assert!(
            Store::new(&context, "/folder")
                .abandoned()
                .await
                .unwrap()
                .next_batch()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            Store::new(&context, "/other-folder")
                .abandoned()
                .await
                .unwrap()
                .next_batch()
                .await
                .unwrap()
                .is_empty()
        );
        let mut abandoned = store.abandoned().await.unwrap().next_batch().await.unwrap();
        assert_eq!(abandoned.len(), 1);
        assert_eq!(abandoned[0].request[0], marker);
        assert!(
            store
                .abandoned()
                .await
                .unwrap()
                .next_batch()
                .await
                .unwrap()
                .is_empty()
        );
        abandoned.pop().unwrap().retire().await;
        assert!(
            store
                .abandoned()
                .await
                .unwrap()
                .next_batch()
                .await
                .unwrap()
                .is_empty()
        );
        std::fs::remove_dir_all(state).unwrap();
    }
}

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
    scope: [String; 3],
}

#[derive(Debug)]
pub(super) struct Abandoned {
    entries: VecDeque<PathBuf>,
    scope: [String; 3],
    cursor: Option<PathBuf>,
    cursor_lease: Option<File>,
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
            scope: [context.host.clone(), context.login.clone(), parent.into()],
        }
    }

    /// This must finish before sending any remote request that can OPEN the
    /// marker. A crash during receipt creation therefore owns no remote file.
    pub(super) async fn remember(&self, marker: &str, nonce: &str) -> Result<Receipt, SftpError> {
        let directory = self.directory.clone();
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
            // Existing directories are the state storage's durable boundary.
            // Sync new entries through their containing existing directory,
            // without reopening unchanged ancestors above it for reading.
            let boundary = directory
                .ancestors()
                .find(|path| path.is_dir())
                .ok_or(std::io::ErrorKind::NotFound)?
                .to_owned();
            std::fs::create_dir_all(&directory)?;
            let path = directory.join(&request[0]);
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&path)?;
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
                &boundary,
                tauminus_pty::transfer_recovery::sync_directory,
            )?;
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
        let scope = self.scope.clone();
        tokio::task::spawn_blocking(move || -> std::io::Result<Abandoned> {
            use std::io::Read as _;
            let empty = || Abandoned {
                entries: VecDeque::new(),
                scope: scope.clone(),
                cursor: None,
                cursor_lease: None,
            };
            let listing = match std::fs::read_dir(&directory) {
                Ok(listing) => listing,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(empty()),
                Err(error) => return Err(error),
            };
            // Only pre-capture cleanup uses this nonblocking cursor lease.
            // Probe, publication and restore never acquire it.
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).create(true).truncate(false);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let lease = options.open(directory.join(".cleanup.lock"))?;
            match lease.try_lock() {
                Ok(()) => {}
                Err(std::fs::TryLockError::WouldBlock) => return Ok(empty()),
                Err(std::fs::TryLockError::Error(error)) => return Err(error),
            }
            let cursor = directory.join(".cleanup-cursor");
            let position = match File::open(&cursor) {
                Ok(file) => {
                    let mut text = String::new();
                    file.take(128).read_to_string(&mut text)?;
                    let name = text.trim_end_matches('\n');
                    name.strip_prefix(".tauminus-move-v2-")
                        .is_some_and(token)
                        .then(|| name.to_owned())
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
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
            if let Some(position) = position {
                let start = names.partition_point(|name| name <= &position);
                names.rotate_left(start);
            }
            Ok(Abandoned {
                entries: names.into_iter().map(|name| directory.join(name)).collect(),
                scope,
                cursor: Some(cursor),
                cursor_lease: Some(lease),
            })
        })
        .await
        .map_err(std::io::Error::other)?
        .map_err(SftpError::from)
    }
}

// Persist the receipt and all newly created containing entries through the
// existing durable boundary. Ancestors above that boundary are unchanged.
fn sync_receipt_directories(
    directory: &Path,
    boundary: &Path,
    mut sync: impl FnMut(&Path) -> std::io::Result<()>,
) -> std::io::Result<()> {
    for ancestor in directory.ancestors() {
        sync(ancestor)?;
        if ancestor == boundary {
            return Ok(());
        }
    }
    Err(std::io::ErrorKind::InvalidInput.into())
}

fn save_cursor(path: &Path, marker: &str) -> std::io::Result<()> {
    use rand::RngExt as _;
    let directory = path.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    let temporary = directory.join(format!(
        ".cleanup-next-{:032x}",
        rand::rng().random::<u128>()
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = (|| {
        let mut file = options.open(&temporary)?;
        writeln!(file, "{marker}")?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(&temporary, path)?;
        tauminus_pty::transfer_recovery::sync_directory(directory)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    result
}

impl Abandoned {
    /// Open at most eight receipt leases and inspect at most 32 candidates.
    /// Save progress even past live/absent markers before returning this batch.
    pub(super) async fn next_batch(&mut self) -> Result<Vec<Receipt>, SftpError> {
        let mut entries = std::mem::take(&mut self.entries);
        if entries.is_empty() {
            return Ok(Vec::new());
        }
        let scope = self.scope.clone();
        let cursor = self.cursor.clone();
        let lease = self.cursor_lease.take();
        let (entries, receipts, lease) = tokio::task::spawn_blocking(move || {
            use std::io::{Read as _, Seek as _};
            let mut receipts = Vec::new();
            let mut last = None;
            for _ in 0..32 {
                let Some(path) = entries.pop_front() else {
                    break;
                };
                let name = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .expect("validated receipt name")
                    .to_owned();
                last = Some(name.clone());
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
            if let Some((cursor, last)) = cursor.as_ref().zip(last.as_ref()) {
                save_cursor(cursor, last)?;
            }
            Ok::<_, std::io::Error>((entries, receipts, lease))
        })
        .await
        .map_err(std::io::Error::other)??;
        self.entries = entries;
        self.cursor_lease = lease;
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
    fn directory_sync_reaches_each_new_entry_and_stops_at_the_existing_boundary() {
        let boundary = std::env::temp_dir().join("durable-state-boundary");
        let directory = boundary.join("new-state/markers/scope");
        let mut synced = Vec::new();
        sync_receipt_directories(&directory, &boundary, |path| {
            synced.push(path.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(
            synced,
            [
                directory,
                boundary.join("new-state/markers"),
                boundary.join("new-state"),
                boundary
            ]
        );
    }

    #[test]
    fn a_parent_sync_failure_cannot_confirm_the_receipt_directory() {
        let base = std::env::temp_dir();
        let directory = base.join("state/markers/scope");
        let mut reached_parent = false;
        let result = sync_receipt_directories(&directory, &base, |path| {
            if path == base {
                reached_parent = true;
                return Err(std::io::ErrorKind::PermissionDenied.into());
            }
            Ok(())
        });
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
    async fn a_new_cleanup_resumes_past_receipts_for_absent_markers() {
        use rand::RngExt as _;
        let context = SftpMoveMarkers {
            state: std::env::temp_dir().join(format!(
                "tauminus-fair-receipts-{:032x}",
                rand::rng().random::<u128>()
            )),
            host: "host".into(),
            login: "login".into(),
        };
        for index in 0..40 {
            drop(
                Store::new(&context, "/folder")
                    .remember(
                        &format!(".tauminus-move-v2-{index:032x}"),
                        &format!("{:032x}", index + 1),
                    )
                    .await
                    .unwrap(),
            );
        }
        let mut visited = std::collections::BTreeSet::new();
        for _ in 0..5 {
            let batch = Store::new(&context, "/folder")
                .abandoned()
                .await
                .unwrap()
                .next_batch()
                .await
                .unwrap();
            assert!(batch.len() <= 8);
            for receipt in &batch {
                visited.insert(receipt.request[0].clone());
            }
            // No remote marker appeared. Keep its receipt for a possible late OPEN.
            drop(batch);
        }
        assert_eq!(
            visited.len(),
            40,
            "a later Replace must reach every retained request"
        );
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

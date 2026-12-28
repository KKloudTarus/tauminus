// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Each request owns an immutable receipt and holds its own lock until its
//! remote cleanup ends. A new Replace skips live requests without waiting.

use std::{fs::File, io::Write, path::PathBuf};

use data_encoding::HEXLOWER;
use tauminus_app::ports::{SftpError, SftpMoveMarkers};

#[derive(Debug)]
pub(super) struct Store {
    directory: PathBuf,
    scope: [String; 3],
}

#[derive(Debug)]
pub(super) struct Abandoned {
    entries: Option<std::fs::ReadDir>,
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
            tauminus_pty::transfer_recovery::sync_directory(&directory)?;
            if let Some(parent) = directory.parent() {
                tauminus_pty::transfer_recovery::sync_directory(parent)?;
                if let Some(state) = parent.parent() {
                    tauminus_pty::transfer_recovery::sync_directory(state)?;
                }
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
        let entries = tokio::task::spawn_blocking(move || match std::fs::read_dir(directory) {
            Ok(entries) => Ok(Some(entries)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        })
        .await
        .map_err(std::io::Error::other)??;
        Ok(Abandoned {
            entries,
            scope: self.scope.clone(),
        })
    }
}

impl Abandoned {
    /// Keep at most eight receipt leases open, and advance past absent remote
    /// markers rather than repeatedly reconsidering the first batch.
    pub(super) async fn next_batch(&mut self) -> Result<Vec<Receipt>, SftpError> {
        let Some(mut entries) = self.entries.take() else {
            return Ok(Vec::new());
        };
        let scope = self.scope.clone();
        let (entries, receipts) = tokio::task::spawn_blocking(move || {
            use std::io::{Read as _, Seek as _};
            let mut receipts = Vec::new();
            for entry in entries.by_ref() {
                let entry = entry?;
                let name = entry.file_name();
                let Some(name) = name.to_str() else { continue };
                if !name.strip_prefix(".tauminus-move-v2-").is_some_and(token)
                    || !entry.file_type()?.is_file()
                {
                    continue;
                }
                let mut file = match std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(entry.path())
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
                    path: entry.path(),
                    _lease: file,
                    request: [name.into(), nonce.into()],
                });
                if receipts.len() == 8 {
                    break;
                }
            }
            Ok::<_, std::io::Error>((entries, receipts))
        })
        .await
        .map_err(std::io::Error::other)??;
        self.entries = Some(entries);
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

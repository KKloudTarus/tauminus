// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Completed free-name stages are no longer writable resume candidates. Keep
//! immutable ownership until publication or cleanup is actually confirmed.

use std::path::{Path, PathBuf};

use tauminus_app::ports::SftpError;

use super::{
    Sftp, archive_stage_receipt, discard_receipt, is_absent, is_part_name, read_part_record,
    remove_if_file, server_error, with_suffix,
};

#[derive(Debug)]
pub(super) struct Receipt {
    base: PathBuf,
    path: PathBuf,
    part: String,
    target: String,
}

impl Receipt {
    pub(super) async fn begin(active: &Path, part: &str, target: &str) -> Result<Self, SftpError> {
        let base = active.with_extension("");
        let path = archive_stage_receipt(&base, active, target, ".publishing").await?;
        if read_part_record(&path)
            .await
            .is_none_or(|(named, _, _)| named != part)
        {
            return Err(SftpError::Server(format!(
                "The staging receipt changed before publishing {part} to {target}; its metadata was kept at {}",
                path.display()
            )));
        }
        Ok(Self {
            base,
            path,
            part: part.into(),
            target: target.into(),
        })
    }

    pub(super) async fn retire(self) -> Result<(), SftpError> {
        remove_if_file(&self.path).await?;
        remove_empty_parent(&self.path).await;
        Ok(())
    }

    pub(super) async fn failed(self, sftp: &Sftp, error: SftpError) -> SftpError {
        if matches!(
            &error,
            SftpError::PublicationIncomplete(_) | SftpError::ConflictWithStage(_)
        ) {
            // Never make an uncertain publication writable or automatically
            // delete its only staging name on a subsequent resume.
            return error;
        }
        let queued = archive_stage_receipt(&self.base, &self.path, &self.target, ".discards").await;
        let pending = match queued {
            Ok(path) => path,
            Err(cleanup) => {
                tracing::warn!(?cleanup, part = %self.part, "unpublished stage receipt remains pending");
                return if matches!(error, SftpError::Closed) {
                    error
                } else {
                    SftpError::Server(format!(
                        "{error}; cleanup of the unpublished stage at {} could not be recorded ({cleanup}). Its publication receipt was kept; check {} before retrying.",
                        self.part, self.target
                    ))
                };
            }
        };
        remove_empty_parent(&self.path).await;
        if !matches!(error, SftpError::Closed) {
            match discard_receipt(sftp, &pending, &self.target).await {
                Ok(()) => remove_empty_parent(&pending).await,
                Err(cleanup) => {
                    if matches!(error, SftpError::Exists(_)) {
                        return SftpError::ConflictWithStage(format!(
                            "{} already exists. The unpublished stage at {} could not be removed ({cleanup}); its cleanup receipt was kept.",
                            self.target, self.part
                        ));
                    }
                    tracing::warn!(?cleanup, part = %self.part, "unpublished stage remains available to Discard");
                }
            }
        }
        error
    }
}

async fn remove_empty_parent(path: &Path) {
    if let Some(directory) = path.parent() {
        // A different publication may still own another entry.
        let _ = tokio::fs::remove_dir(directory).await;
    }
}

/// A crashed or unconfirmed publication is not a writable stage. It can be
/// retired once its staging name is absent; otherwise name both paths and
/// preserve it for inspection rather than resuming or deleting it blindly.
pub(super) async fn check_pending(sftp: &Sftp, base: &Path, target: &str) -> Result<(), SftpError> {
    let directory = with_suffix(base, ".publishing");
    match tokio::fs::symlink_metadata(&directory).await {
        Ok(meta) if meta.is_dir() => {}
        Ok(_) => {
            return Err(SftpError::Server(format!(
                "The publication receipt directory for {target} is not a directory"
            )));
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let mut entries = tokio::fs::read_dir(&directory).await?;
    while let Some(entry) = entries.next_entry().await? {
        let (part, _, _) = read_part_record(&entry.path()).await
            .filter(|(part, _, _)| is_part_name(part, target))
            .ok_or_else(|| SftpError::Server(format!(
                "The pending publication receipt for {target} cannot be verified at {}; it was kept", entry.path().display()
            )))?;
        match sftp.raw.lstat(part.as_str()).await {
            Err(error) if is_absent(&error) => remove_if_file(&entry.path()).await?,
            Err(error) => return Err(server_error(error)),
            Ok(_) => {
                return Err(SftpError::PublicationIncomplete(format!(
                    "Publication from {part} to {target} was not confirmed. Check both paths before retrying; the staging file and its receipt were kept."
                )));
            }
        }
    }
    drop(entries);
    let _ = tokio::fs::remove_dir(directory).await;
    Ok(())
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What becomes of a completed stage when it is given a free name. Every
//! publication ends in one [`Outcome`], and only [`Receipt::settle`] turns it
//! into a result.
//!
//! The stage's resume record is moved to a receipt before the server is asked
//! for anything, so no later try writes to a stage that may already be the
//! public file. A crash leaves either the record or the whole receipt. A
//! receipt without [`CLEANUP`] belongs to a publication nobody confirmed.

use std::path::{Path, PathBuf};

use tauminus_app::ports::SftpError;
use tokio::io::{AsyncSeekExt as _, AsyncWriteExt as _};

use super::{
    Recorded, Sftp, archive_receipt, discard_receipt, is_absent, is_part_name, open_private,
    read_part_record, read_private_text, remove_if_file, server_error, with_suffix,
};

const RECEIPT: &str = ".publication";
/// The last line of a receipt whose stage is known to be only a leftover.
const CLEANUP: &str = "cleanup";

/// How giving a completed stage its public name ended.
#[derive(Debug)]
pub(super) enum Outcome {
    /// The file is at its public name. With `stage_left` the staging name is
    /// another name of it, or a copy.
    Published { stage_left: bool },
    /// The public name was not given to this file.
    NotPublished(SftpError),
    /// Nothing says whether it was, or the public file may be incomplete.
    Uncertain(String),
}

#[derive(Debug)]
pub(super) struct Receipt {
    base: PathBuf,
    path: PathBuf,
    part: String,
    target: String,
    /// Keep access to our complete receipt while the remote operation runs.
    /// A later parent permission change must not erase a known outcome.
    file: tokio::fs::File,
}

impl Receipt {
    /// Until this returns, the resume record still owns the stage.
    pub(super) async fn begin(active: &Path, part: &str, target: &str) -> Result<Self, SftpError> {
        let base = active.with_extension("");
        let path = with_suffix(&base, RECEIPT);
        if read_part_record(active)
            .await
            .is_none_or(|(named, _, _)| named != part || !is_part_name(part, target))
        {
            return Err(SftpError::Server(format!(
                "The staging record changed before publishing {part} to {target}. It was kept at {}",
                active.display()
            )));
        }
        let file = open_private(active).await?;
        super::move_receipt(active, &path).await?;
        Ok(Self {
            base,
            path,
            part: part.into(),
            target: target.into(),
            file,
        })
    }

    /// The result of the transfer, with what the user has to know of one that
    /// is done. `unclosed` says why the stage may still be open on the server.
    pub(super) async fn settle(
        self,
        sftp: &Sftp,
        outcome: Outcome,
        unclosed: Option<SftpError>,
    ) -> Result<Option<String>, SftpError> {
        match outcome {
            Outcome::Published { stage_left } => Ok(self.published(sftp, stage_left).await),
            Outcome::NotPublished(error) => Err(self.not_published(sftp, error, unclosed).await),
            Outcome::Uncertain(why) => Err(SftpError::PublicationIncomplete(why)),
        }
    }

    async fn published(self, sftp: &Sftp, stage_left: bool) -> Option<String> {
        let Self { part, target, .. } = &self;
        if stage_left
            && let Err(error) = sftp.raw.remove(part.as_str()).await
            && !is_absent(&error)
        {
            if let Err(cleanup) = self.queue_cleanup().await {
                tracing::warn!(?cleanup, %part, "the cleanup of a published stage was not recorded");
            }
            return Some(format!(
                "The file is at {target}. Its staging name {part} could not be removed ({error})."
            ));
        }
        let error = remove_if_file(&self.path).await.err()?;
        Some(format!(
            "The file is at {target}. The local record of its transfer could not be removed \
             ({error}). The next transfer to {target} removes it."
        ))
    }

    async fn not_published(
        self,
        sftp: &Sftp,
        error: SftpError,
        unclosed: Option<SftpError>,
    ) -> SftpError {
        let Self { part, target, .. } = &self;
        let queued = self.queue_cleanup().await;
        if matches!(error, SftpError::Closed) {
            return error;
        }
        if let Some(close) = unclosed {
            // Some servers do not remove an open file. The queue tries later.
            return match error {
                SftpError::Exists(_) => SftpError::ConflictWithStage(format!(
                    "{target} already exists. The server did not confirm closing {part} ({close}); the staged file is kept."
                )),
                error => error,
            };
        }
        let pending = queued.as_ref().unwrap_or(&self.path);
        let Err(cleanup) = discard_receipt(sftp, pending, target).await else {
            remove_empty_queue(&self.base).await;
            return error;
        };
        tracing::warn!(?cleanup, ?queued, %part, "an unpublished stage was not removed");
        match (error, queued) {
            (SftpError::Exists(_), _) => SftpError::ConflictWithStage(format!(
                "{target} already exists. The unpublished stage at {part} could not be removed ({cleanup}); its cleanup receipt was kept."
            )),
            (error @ SftpError::Cancelled, _) | (error, Ok(_)) => error,
            (error, Err(record)) => SftpError::Server(format!(
                "{error}. The unpublished stage at {part} could not be removed ({cleanup}), and its cleanup could not be recorded ({record})."
            )),
        }
    }

    /// Hands the stage to the cleanup that Retry and Discard run. Returns
    /// where its receipt is.
    async fn queue_cleanup(&self) -> Result<PathBuf, SftpError> {
        match archive_receipt(&self.base, &self.path, &self.target).await {
            Ok(queued) => Ok(queued),
            // The folder may be shut while the receipt itself is not.
            Err(error) => {
                tracing::warn!(?error, "a stage receipt was not queued; marking it instead");
                mark_cleanup(&self.file).await?;
                Ok(self.path.clone())
            }
        }
    }
}

async fn mark_cleanup(receipt: &tokio::fs::File) -> Result<(), SftpError> {
    let mut file = receipt.try_clone().await?;
    file.seek(std::io::SeekFrom::End(0)).await?;
    file.write_all(format!("{CLEANUP}\n").as_bytes()).await?;
    file.sync_all().await?;
    Ok(())
}

async fn read_receipt(path: &Path, target: &str) -> Option<(Recorded, bool)> {
    let recorded = read_part_record(path)
        .await
        .filter(|(part, _, _)| is_part_name(part, target))?;
    let text = read_private_text(path, super::MAX_RECORD).await?;
    Some((recorded, text.lines().nth(3) == Some(CLEANUP)))
}

async fn remove_empty_queue(base: &Path) {
    // Another stage may still have a receipt there.
    let _ = tokio::fs::remove_dir(with_suffix(base, ".discards")).await;
}

/// Settles the receipt an earlier publication to `target` left, before
/// anything else looks at the target. One that is known to need only cleanup
/// goes to the cleanup queue. An unconfirmed one is over once its staging name
/// is gone; until then both paths are named and nothing is changed.
pub(super) async fn check_pending(sftp: &Sftp, base: &Path, target: &str) -> Result<(), SftpError> {
    let path = with_suffix(base, RECEIPT);
    match tokio::fs::symlink_metadata(&path).await {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    let Some(((part, _, _), cleanup)) = read_receipt(&path, target).await else {
        return Err(SftpError::Server(format!(
            "The pending publication receipt for {target} cannot be verified at {}; it was kept",
            path.display()
        )));
    };
    if cleanup {
        archive_receipt(base, &path, target).await?;
        return Ok(());
    }
    match sftp.raw.lstat(part.as_str()).await {
        Err(error) if is_absent(&error) => Ok(remove_if_file(&path).await?),
        Err(error) => Err(server_error(error)),
        Ok(_) => Err(SftpError::PublicationIncomplete(format!(
            "Publication from {part} to {target} was not confirmed. Check both paths before retrying; the staging file and its receipt were kept."
        ))),
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The two ends of a host-to-host copy: a reader on the source and the
//! partial copy on the destination, as the app's copy loop drives them.
//!
//! The destination keeps the same part file and records an upload does (a
//! `<target>.tauminus-part-<tag>` beside the target, a small record in the
//! state folder), so a stopped copy resumes. Nothing of the file's data is
//! written on this machine.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use tokio::sync::watch;

use russh_sftp::protocol::{FileAttributes, OpenFlags};
use sha2::{Digest, Sha256};
use tauminus_app::ports::{
    BoxFuture, CopyMeta, CopyPublication, EntryKind, HostCopy, RemoteEntry, RemoteMetadata,
    RemoteRead, RemoteWrite, SftpError, SftpPort as _,
};
use tauminus_domain::{Source, Start, copy_mode, plan, remote_join, remote_parent};

use super::{
    OpenGuard, PartRecord, Recorded, approval_matches, copy_hosts, copy_record_name,
    create_private, fresh_part, is_part_name, may_discard, open_resumable, owner_path, read_owner,
    read_part_record, read_record, read_remote, remove_if_file, remove_part, resumable,
    target_state, with_suffix, write_owner,
};
use crate::sftp::copy_directory::MoveError;
use crate::sftp::{Sftp, base_name, is_eof, server_error};

/// Opens `path` for reading, as a regular file.
pub(in crate::sftp) async fn open_read(
    sftp: Sftp,
    path: &str,
) -> Result<Arc<dyn RemoteRead>, SftpError> {
    let attrs = sftp.raw.stat(path).await.map_err(server_error)?.attrs;
    // The entry reads an unknown size as 0; a copy of "nothing" would
    // publish an empty file. Refused before the destination is touched.
    if attrs.size.is_none() {
        return Err(SftpError::Server(
            "the source host does not report the file size".into(),
        ));
    }
    let mut entry = sftp.stat_path(path).await?;
    if entry.kind != EntryKind::File {
        return Err(SftpError::Server(format!("{path} is not a file")));
    }
    base_name(path).clone_into(&mut entry.name);
    let handle = sftp
        .raw
        .open(path, OpenFlags::READ, FileAttributes::default())
        .await
        .map_err(server_error)?
        .handle;
    Ok(Arc::new(Reader {
        sftp,
        handle,
        entry,
    }))
}

struct Reader {
    sftp: Sftp,
    handle: String,
    entry: RemoteEntry,
}

impl Reader {
    async fn attributes(&self) -> Result<FileAttributes, SftpError> {
        Ok(self
            .sftp
            .raw
            .fstat(self.handle.as_str())
            .await
            .map_err(server_error)?
            .attrs)
    }
}

impl RemoteRead for Reader {
    fn entry(&self) -> &RemoteEntry {
        &self.entry
    }

    fn chunk(&self) -> u32 {
        self.sftp.read_len
    }

    fn read(&self, offset: u64, len: u32) -> BoxFuture<'_, Result<Vec<u8>, SftpError>> {
        Box::pin(async move {
            let want = len as usize;
            let mut out: Vec<u8> = Vec::new();
            while out.len() < want {
                let rest = u32::try_from(want - out.len()).unwrap_or(len);
                let at = offset + out.len() as u64;
                match self.sftp.raw.read(self.handle.as_str(), at, rest).await {
                    // The usual reply covers the request: no second copy.
                    Ok(more) if out.is_empty() && more.data.len() == want => return Ok(more.data),
                    Ok(more) if !more.data.is_empty() && more.data.len() <= rest as usize => {
                        out.reserve_exact(want - out.len());
                        out.extend_from_slice(&more.data);
                    }
                    // The file is shorter than it was when the copy began.
                    Ok(more) if more.data.is_empty() => return Err(SftpError::Changed),
                    Ok(_) => {
                        return Err(SftpError::Server(
                            "the server sent more than was asked".into(),
                        ));
                    }
                    Err(error) if is_eof(&error) => return Err(SftpError::Changed),
                    Err(error) => return Err(server_error(error)),
                }
            }
            Ok(out)
        })
    }

    fn fstat(&self) -> BoxFuture<'_, Result<RemoteEntry, SftpError>> {
        Box::pin(async move {
            let attrs = self.attributes().await?;
            if attrs.size.is_none() {
                return Err(SftpError::Server(
                    "the source host does not report the file size".into(),
                ));
            }
            let mut entry = crate::sftp::entry(self.entry.name.clone(), &attrs);
            entry.kind = self.entry.kind;
            Ok(entry)
        })
    }

    fn snapshot_metadata(&self) -> BoxFuture<'_, Result<RemoteMetadata, SftpError>> {
        Box::pin(async move { Ok(crate::sftp::snapshot_metadata(&self.attributes().await?)) })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.sftp.raw.close(self.handle.as_str()).await;
        })
    }
}

/// A SHA-256 of the part file's bytes from offset 0, as they are fed in
/// order. `None` once the bytes are not known from the start: a part file
/// that was continued (its prefix was written by an earlier run and is not
/// read back), or a feed out of sequence.
pub(super) struct Hashing {
    sha: Option<Sha256>,
    upto: u64,
}

impl Hashing {
    pub(super) fn from(offset: u64) -> Self {
        Self {
            sha: (offset == 0).then(Sha256::new),
            upto: offset,
        }
    }

    /// Takes the bytes at `at`: the next ones, or the digest is dropped.
    pub(super) fn feed(&mut self, at: u64, data: &[u8]) {
        if self.upto != at {
            self.sha = None;
        }
        if let Some(sha) = self.sha.as_mut() {
            sha.update(data);
            self.upto += data.len() as u64;
        }
    }

    /// The digest of `[0, size)`, when exactly those bytes were fed.
    fn digest(&self, size: u64) -> Option<[u8; 32]> {
        let sha = self.sha.as_ref()?;
        (self.upto == size).then(|| sha.clone().finalize().into())
    }
}

/// The open part file.
struct Slot {
    part: String,
    handle: String,
    owner: Option<u32>,
}

struct Writer {
    interactive: bool,
    sftp: Sftp,
    job: HostCopy,
    approval: Option<tauminus_app::FileVersion>,
    origin: Mutex<Option<String>>,
    now: Source,
    record: PathBuf,
    part_record: PathBuf,
    slot: Mutex<Slot>,
    offset: AtomicU64,
    /// The prefix known whole, absolute.
    acked: AtomicU64,
    /// [`RemoteWrite::finish`] ran: nothing is left to keep or remove.
    ended: AtomicBool,
    hashing: Mutex<Hashing>,
    /// What the user has to know of the finished copy.
    note: OnceLock<String>,
}

/// Publishes the part written by the upload pipeline through the same
/// swap and recovery path as a host-to-host copy.
pub(super) async fn finish_upload(
    sftp: &Sftp,
    job: HostCopy,
    approval: Option<tauminus_app::FileVersion>,
    (now, record, part_record): (Source, PathBuf, PathBuf),
    (part, handle, owner): (String, String, Option<u32>),
    hashing: Hashing,
    meta: CopyMeta,
) -> Result<Option<String>, SftpError> {
    let size = now.size;
    let writer = Writer {
        interactive: true,
        sftp: sftp.clone(),
        job,
        approval,
        origin: Mutex::new(None),
        now,
        record,
        part_record,
        slot: Mutex::new(Slot {
            part,
            handle,
            owner,
        }),
        offset: AtomicU64::new(size),
        acked: AtomicU64::new(size),
        ended: AtomicBool::new(false),
        hashing: Mutex::new(hashing),
        note: OnceLock::new(),
    };
    let result = writer.finish(meta).await;
    if result.is_err() {
        writer.abort(writer.job.resume).await;
    }
    result.map(|()| writer.warning())
}

/// Opens the destination of `job`: the part file its record names when it
/// may continue, else a new one. Nothing is replaced until
/// [`RemoteWrite::finish`].
pub(in crate::sftp) async fn open_write(
    sftp: Sftp,
    job: &HostCopy,
    source: &RemoteEntry,
    publication: CopyPublication,
) -> Result<Arc<dyn RemoteWrite>, SftpError> {
    let (interactive, approval) = match publication {
        CopyPublication::Standard => (false, None),
        CopyPublication::Interactive(version) => (true, version),
    };
    tokio::fs::create_dir_all(&job.state).await?;
    // A swap an earlier try left half done is settled before the target is
    // looked at: its path may be empty only because the file is aside.
    reconcile_swap(&sftp, job, interactive).await?;
    let record = job.state.join(copy_record_name(&job.to_host, &job.to));
    super::publication::check_pending(&sftp, &record, &job.to).await?;
    // A stage that cannot be removed yet waits in the queue, as for an upload.
    match super::discard_stage_directory(&sftp, &record, &job.to).await {
        Err(SftpError::Closed) => return Err(SftpError::Closed),
        Err(error) => tracing::warn!(?error, "an earlier copy stage remains pending cleanup"),
        Ok(()) => {}
    }
    // `lstat`: a link at the target is replaced by the file, never written
    // through. Only a confirmed absence is an absent target.
    let existing = target_state(
        sftp.raw.lstat(job.to.as_str()).await.map(|a| a.attrs),
        job.overwrite,
    )?;
    if (!job.overwrite && existing.is_some()) || !approval_matches(approval, existing.as_ref()) {
        return Err(SftpError::Exists(job.to.clone()));
    }
    if interactive && job.overwrite {
        sftp.require_exclusive_move().await?;
    }
    let now = Source {
        host: copy_hosts(job),
        path: format!("{}\n{}", job.to, job.from),
        size: source.size,
        modified: source.modified.unwrap_or(0),
    };
    let part_record = with_suffix(&record, ".part");
    let recorded = read_record(&record)
        .await
        .zip(read_part_record(&part_record).await);
    // Without a time from the source, a changed file cannot be told apart.
    let resumable = job.resume && source.modified.is_some();
    let kept = match &recorded {
        Some((recorded, (part, acked, owner))) if resumable && is_part_name(part, &job.to) => {
            continue_part(&sftp, recorded, &now, part, *acked, *owner).await
        }
        _ => None,
    };
    // A dropped open (a pause or a cancel) closes the handle, and removes
    // the part file only when this try made it: one it continues stays.
    let (part, handle, offset, owner, guard) = if let Some(kept) = kept {
        let guard = OpenGuard::new(&sftp, None);
        guard.set_handle(&kept.1);
        // A resumed part file is now this run's to discard. When that
        // cannot be written the handle is closed, not left open.
        if let Err(error) = write_owner(&record, job.owner).await {
            guard.disarm();
            let _ = sftp.raw.close(kept.1.as_str()).await;
            return Err(error);
        }
        (kept.0, kept.1, kept.2, kept.3, guard)
    } else {
        // The record is about to be replaced: the partial copy it names
        // goes first, or it would be left on the server with no record.
        discard_replaced(&sftp, job, recorded.as_ref(), &record).await?;
        let (part, handle, offset, owner) =
            fresh_part(&sftp, (&job.to, job.owner), &record, &part_record, &now).await?;
        let guard = OpenGuard::new(&sftp, Some(&part));
        guard.set_handle(&handle);
        (part, handle, offset, owner, guard)
    };
    guard.disarm();
    Ok(Arc::new(Writer {
        interactive,
        sftp,
        job: job.clone(),
        approval,
        origin: Mutex::new(None),
        now,
        record,
        part_record,
        slot: Mutex::new(Slot {
            part,
            handle,
            owner,
        }),
        offset: AtomicU64::new(offset),
        acked: AtomicU64::new(offset),
        ended: AtomicBool::new(false),
        hashing: Mutex::new(Hashing::from(offset)),
        note: OnceLock::new(),
    }))
}

/// What `lstat` of the target says: the attributes of what is there, or
/// nothing when the server says there is no such file. Every other failure
/// is the lookup's own, and something that is there with no permissions
/// reported (so not known to be anything but a regular file) cannot be
/// replaced safely: the copy could widen it.
/// Removes the partial copy an old record names before a new record
/// replaces it. Copies keep records of their own, so the old one is of a
/// copy to this same target (maybe of another source): its partial file is
/// no use to this one and goes. A part file that a newer owner took, or
/// that cannot be removed, fails the open and keeps the old record: it is
/// never left on the server with no record. A part file whose name is not
/// one a copy gives is not trusted and is left alone.
async fn discard_replaced(
    sftp: &Sftp,
    job: &HostCopy,
    recorded: Option<&(Source, Recorded)>,
    record: &Path,
) -> Result<(), SftpError> {
    let Some((_, (part, _, _))) = recorded else {
        return Ok(());
    };
    if !is_part_name(part, &job.to) {
        return Ok(());
    }
    if !may_discard(job.owner, read_owner(record).await) {
        return Err(SftpError::Server(
            "another transfer owns the partial copy of this target; resume or cancel it first"
                .into(),
        ));
    }
    remove_part(sftp, part).await.map_err(|error| match error {
        SftpError::Closed => error,
        other => SftpError::Server(format!(
            "could not remove the earlier partial copy ({other}); it was kept"
        )),
    })
}

/// The part file of an earlier try, open to continue, when its record
/// matches the source as it is now.
async fn continue_part(
    sftp: &Sftp,
    recorded: &Source,
    now: &Source,
    part: &str,
    acked: u64,
    owner: Option<u32>,
) -> Option<(String, String, u64, Option<u32>)> {
    let size = resumable(sftp, part).await?;
    // Writes may land out of order; only the prefix acknowledged in order
    // is known whole.
    let Start::Resume { offset } = plan(Some(recorded), now, size.min(acked)) else {
        return None;
    };
    let handle = open_resumable(sftp, part, offset, owner).await?;
    Some((part.to_owned(), handle, offset, owner))
}

impl Writer {
    fn origin_proof(&self) -> Option<String> {
        self.origin
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.slot.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn hashing(&self) -> std::sync::MutexGuard<'_, Hashing> {
        self.hashing.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The digest of the whole part file, when every byte of it was fed
    /// from offset 0 in this run.
    fn digest(&self) -> Option<[u8; 32]> {
        self.hashing().digest(self.now.size)
    }

    /// The copy is over, in place or removed: no part file or record is
    /// left to keep, and an abort has nothing to do. A copy that fails
    /// before this point keeps its part file for [`RemoteWrite::abort`]
    /// to keep or remove.
    async fn forget(&self) {
        let _ = remove_if_file(&self.record).await;
        let _ = remove_if_file(&self.part_record).await;
        let _ = remove_if_file(&owner_path(&self.record)).await;
        self.ended.store(true, Ordering::Relaxed);
    }

    /// Fails unless the open part file has no more access than `mode`,
    /// special bits included. The file's own report is the only proof: no
    /// report means no copy, and the part file stays for a resume.
    /// Returns the file's attributes as the server reports them.
    async fn verify_mode(&self, handle: &str, mode: u32) -> Result<FileAttributes, SftpError> {
        let attrs = match self.sftp.raw.fstat(handle).await {
            Ok(reply) => reply.attrs,
            // A lost link is not a refusal: the queue tries again.
            Err(error) => match server_error(error) {
                SftpError::Closed => return Err(SftpError::Closed),
                _ => FileAttributes::empty(),
            },
        };
        check_mode(attrs.permissions, mode)?;
        Ok(attrs)
    }

    /// Removes the part file and then its records. The records stay when
    /// the part file could not be removed (and was not confirmed absent), so
    /// it is never left on the server with nothing that names it.
    async fn drop_part(&self, part: &str) -> Result<(), SftpError> {
        if is_part_name(part, &self.job.to) {
            remove_part(&self.sftp, part).await?;
        }
        self.forget().await;
        Ok(())
    }

    fn swap_path(&self) -> PathBuf {
        swap_record(&self.job)
    }

    async fn clear_swap(&self) {
        let _ = remove_if_file(&self.swap_path()).await;
    }

    /// The copy is in place: say so in the record, which is the one proof it
    /// is ours, and delete the file it replaced. This is the only place that
    /// deletes it, and a file the user chose to replace never gets here, see
    /// [`Self::leave_aside`]. If the record cannot be written, or the deletion fails,
    /// the file stays, and the user is told its name: nobody watches it from
    /// here on, so no later try may take it for the file this copy replaced.
    async fn finish_swap(&self, old: &str) -> Result<(), SftpError> {
        let written = write_swap(
            &self.swap_path(),
            &Swap {
                exclusive: false,
                state: SwapState::Published,
                proof: None,
                origin: self.origin_proof(),
                host: Some(self.job.to_host.clone()),
                login: self.job.to_login.clone(),
                target: self.job.to.clone(),
                aside: old.to_owned(),
            },
        )
        .await;
        if let Err(error) = written {
            self.forget().await;
            // The data is in place; only the record of it is not. Say so,
            // and where the rest is, so nothing is transferred again.
            return Err(SftpError::Server(format!(
                "the copy is in place at {to}, and no new transfer is needed. Its record \
                 could not be saved ({error}), so the file it replaced was kept as {old}. \
                 Delete that file if you do not need it, or give it another name: until then no \
                 transfer replaces {to}. Check the free space and the access to {record} too",
                to = self.job.to,
                record = self.swap_path().display(),
            )));
        }
        #[cfg(any(test, feature = "testing"))]
        crate::testing::reached(crate::testing::Step::EndSwap, &self.job.to);
        if let Err(error) = self.sftp.raw.remove(old).await
            && !is_absent(&error)
        {
            tracing::warn!(%old, ?error, "the file a copy replaced could not be removed");
            let _ = self.note.set(format!(
                "The file this replaced could not be deleted and may still be there as \
                 {old}. Delete it if you do not need it."
            ));
        }
        self.clear_swap().await;
        self.forget().await;
        Ok(())
    }

    /// The copy is in place of a file the user chose to replace, which stays at
    /// `old` for good. SFTP deletes by name only. Since that file was compared,
    /// a program may have written to it, or saved another one under its name.
    async fn leave_aside(&self, old: &str) {
        #[cfg(any(test, feature = "testing"))]
        crate::testing::reached(crate::testing::Step::EndSwap, &self.job.to);
        let _ = self.note.set(format!(
            "The file this replaced was kept as {old}. Delete it if you do not need it."
        ));
        self.clear_swap().await;
        self.forget().await;
    }

    /// What is left to do once the part file was published, or was not. `aside`
    /// is the file it replaces.
    async fn settle(
        &self,
        published: Result<(), SftpError>,
        aside: Option<String>,
        (part, handle): (&str, &str),
    ) -> Result<(), SftpError> {
        match (published, aside) {
            (Ok(()), None) => {
                self.forget().await;
                Ok(())
            }
            (Ok(()), Some(old)) if self.interactive => {
                self.leave_aside(&old).await;
                Ok(())
            }
            (Ok(()), Some(old)) => self.finish_swap(&old).await,
            (Err(error @ SftpError::Exists(_)), None)
                if self.interactive && !self.job.overwrite =>
            {
                Err(error)
            }
            (Err(SftpError::Exists(_)), None) if !self.job.overwrite => {
                self.conflict(part, handle).await
            }
            (Err(SftpError::Exists(_)), None) => Err(SftpError::Server(
                "a file appeared at the target while the copy was finishing, \
                 so it was not replaced; try again"
                    .into(),
            )),
            (Err(SftpError::Exists(_)), Some(old)) => Err(SftpError::Server(format!(
                "a file appeared at {} while the copy was finishing, so it was not \
                 replaced; the file it was to replace is kept as {old}",
                self.job.to
            ))),
            (Err(error @ SftpError::PublicationIncomplete(_)), Some(_)) => {
                // The captured identity is no longer confirmed. Neither restore
                // this candidate nor delete the completed stage on abort.
                self.ended.store(true, Ordering::Relaxed);
                Err(error)
            }
            (Err(error), Some(old)) => Err(self.restore(&old, error).await),
            (Err(error), None) => Err(error),
        }
    }

    /// The mode of the file moved aside, which the copy is judged by: its
    /// permissions, or nothing for a link (replaced, not followed). A file
    /// whose permissions are not reported is put back, and the copy fails.
    async fn judge_aside(&self, old: &str) -> Result<Option<u32>, SftpError> {
        let looked = target_state(self.sftp.raw.lstat(old).await.map(|a| a.attrs), true);
        match looked {
            Ok(ref attrs) if !approval_matches(self.approval, attrs.as_ref()) => Err(self
                .restore(old, SftpError::Exists(self.job.to.clone()))
                .await),
            Ok(Some(attrs)) if attrs.is_symlink() => Ok(None),
            Ok(Some(attrs)) => Ok(attrs.permissions),
            Ok(None) => Ok(None),
            Err(error) => Err(self.restore(old, error).await),
        }
    }

    /// Read the approved version while it is still at its public name. The
    /// receipt lets capture recheck identity without reading its contents again.
    async fn version_proof(
        &self,
        path: &str,
        approval: tauminus_app::FileVersion,
    ) -> Result<Option<String>, SftpError> {
        let Some(attrs) = self.sftp.snapshot_metadata(path).await? else {
            return Ok(None);
        };
        let (digest, proof) = match self.sftp.fingerprint_on_host(path).await {
            Ok(found) => found,
            Err(SftpError::Changed) => return Ok(None),
            Err(error) => return Err(error),
        };
        Ok(
            (tauminus_app::FileVersion::of_remote(&attrs, digest) == Some(approval)
                && self.sftp.snapshot_metadata(path).await? == Some(attrs))
            .then_some(proof),
        )
    }

    /// Capture shares the folder's marker history before any public name is
    /// removed. A different account gets its own ownership and lock namespace.
    async fn capture_original(&self, name: &str, proof: Option<&str>) -> Result<(), MoveError> {
        let Some(proof) = proof else {
            return self
                .move_file(&self.job.to, name)
                .await
                .map_err(MoveError::Other);
        };
        self.sftp
            .move_approved(
                &self.job.to,
                name,
                proof,
                &tauminus_app::ports::SftpMoveMarkers::for_copy(&self.job),
            )
            .await
    }

    /// Puts the file moved aside back with a rename that fails if
    /// something is at the target. Returns `error`, or one that names the
    /// file when it could not be put back.
    async fn restore(&self, old: &str, error: SftpError) -> SftpError {
        let restored = if let Some(proof) = self.origin_proof() {
            self.sftp
                .move_original(
                    old,
                    &self.job.to,
                    &proof,
                    &tauminus_app::ports::SftpMoveMarkers::for_copy(&self.job),
                )
                .await
        } else {
            self.move_file(old, &self.job.to).await
        };
        match restored {
            Ok(()) => {
                self.clear_swap().await;
                error
            }
            // It names both paths. The stage stays too: an abort must not
            // remove it, nor a stop hide this.
            Err(back @ SftpError::PublicationIncomplete(_)) => {
                self.ended.store(true, Ordering::Relaxed);
                back
            }
            Err(back) => {
                if matches!(back, SftpError::Closed) || matches!(error, SftpError::Closed) {
                    return SftpError::Closed;
                }
                SftpError::Server(format!(
                    "{error}; the restore of {old} to {} was not confirmed ({back}). Check both paths before retrying.",
                    self.job.to
                ))
            }
        }
    }

    async fn move_file(&self, from: &str, to: &str) -> Result<(), SftpError> {
        if self.interactive {
            return self
                .sftp
                .move_exclusive(
                    from,
                    to,
                    &tauminus_app::ports::SftpMoveMarkers::for_copy(&self.job),
                )
                .await;
        }
        match self.sftp.raw.rename(from, to).await {
            Ok(_) => Ok(()),
            Err(error) if is_absent(&error) => Err(SftpError::Changed),
            Err(error) => Err(server_error(error)),
        }
    }

    /// Sets the part file's mode and time, records the proof of it when it
    /// replaces a file moved aside as `old`, and moves it to the target.
    async fn publish(
        &self,
        part: &str,
        handle: &str,
        mode: u32,
        meta: &CopyMeta,
        old: Option<&str>,
        stop: Option<&watch::Receiver<()>>,
    ) -> Result<(), SftpError> {
        let stage_read = if self.interactive && !self.job.overwrite && mode & 0o400 == 0 {
            Some(super::stage_reader(&self.sftp, part).await?)
        } else {
            None
        };
        let attrs = self.prepare(handle, mode, meta).await?;
        let Some(old) = old else {
            return self.place(part, handle, stop, stage_read, None).await;
        };
        // The part file is final: its bytes, and its type, mode, owner,
        // time and size as the server reports them. The record says so
        // before the rename that publishes it. If the next record is lost,
        // the user can be told whether the target looks like this copy. One
        // that cannot be written stops the copy, and the original goes back.
        let proof = self
            .digest()
            .and_then(|digest| Proof::of(&attrs, digest))
            .filter(|p| p.size == self.now.size);
        write_swap(
            &self.swap_path(),
            &Swap {
                exclusive: self.interactive,
                state: SwapState::Moved,
                proof,
                origin: self.origin_proof(),
                host: Some(self.job.to_host.clone()),
                login: self.job.to_login.clone(),
                target: self.job.to.clone(),
                aside: old.to_owned(),
            },
        )
        .await?;
        self.place(part, handle, stop, stage_read, Some(old)).await
    }

    /// Sets and verifies the open part file's mode and time. Returns its
    /// attributes as the server then reports them.
    async fn prepare(
        &self,
        handle: &str,
        mode: u32,
        meta: &CopyMeta,
    ) -> Result<FileAttributes, SftpError> {
        // Mode and time are set on the handle, so nothing at a path is
        // followed. A server may refuse the time (the copy goes on without
        // it) or both (the part file stays as private as it was made). The
        // mode is verified: a file is never published with more access than
        // it was meant to have.
        let time = meta.modified.and_then(|t| u32::try_from(t).ok());
        let attrs = FileAttributes {
            permissions: Some(mode),
            atime: time,
            mtime: time,
            ..FileAttributes::default()
        };
        if self.sftp.raw.fsetstat(handle, attrs).await.is_err() {
            let only_mode = FileAttributes {
                permissions: Some(mode),
                ..FileAttributes::default()
            };
            let _ = self.sftp.raw.fsetstat(handle, only_mode).await;
        }
        self.verify_mode(handle, mode).await
    }

    /// Closes the part file and moves it to the target with a rename that
    /// fails if anything is there: [`SftpError::Exists`] then.
    async fn place(
        &self,
        part: &str,
        handle: &str,
        stop: Option<&watch::Receiver<()>>,
        source: Option<(String, OpenGuard)>,
        original: Option<&str>,
    ) -> Result<(), SftpError> {
        self.sftp.raw.close(handle).await.map_err(server_error)?;
        if self.interactive && !self.job.overwrite {
            // No abort or retry may re-create a writable receipt for this path.
            self.ended.store(true, Ordering::Relaxed);
            let warning = super::publish_new(
                &self.sftp,
                part,
                &self.job.to,
                &self.part_record,
                stop,
                source,
                &tauminus_app::ports::SftpMoveMarkers::for_copy(&self.job),
            )
            .await?;
            if let Some(warning) = warning {
                let _ = self.note.set(warning);
            }
            return Ok(());
        }
        if self.interactive {
            if let Some((original, proof)) = original.zip(self.origin_proof()) {
                return self
                    .sftp
                    .publish_captured(
                        part,
                        &self.job.to,
                        original,
                        &proof,
                        &tauminus_app::ports::SftpMoveMarkers::for_copy(&self.job),
                    )
                    .await;
            }
            return self
                .sftp
                .move_exclusive(
                    part,
                    &self.job.to,
                    &tauminus_app::ports::SftpMoveMarkers::for_copy(&self.job),
                )
                .await;
        }
        if let Err(error) = self.sftp.raw.rename(part, self.job.to.as_str()).await {
            // The target is in the way only when it can be seen there. Any
            // other failure (a lost connection, a refusal) keeps the part
            // file and its records, so the copy resumes.
            if self.sftp.raw.lstat(self.job.to.as_str()).await.is_ok() {
                return Err(SftpError::Exists(self.job.to.clone()));
            }
            return Err(server_error(error));
        }
        Ok(())
    }

    /// The target is in the way: the partial copy goes, and the copy ends
    /// as Exists. When the part file cannot go, the records stay and the
    /// error says so.
    async fn conflict(&self, part: &str, handle: &str) -> Result<(), SftpError> {
        let _ = self.sftp.raw.close(handle).await;
        match self.drop_part(part).await {
            Ok(()) => Err(SftpError::Exists(self.job.to.clone())),
            Err(SftpError::Closed) => Err(SftpError::Closed),
            Err(error) => Err(SftpError::Server(format!(
                "{} already exists, and the partial copy could not be removed ({error}); \
                 it is kept",
                self.job.to
            ))),
        }
    }

    async fn save(&self) -> std::io::Result<()> {
        let (part, owner) = {
            let slot = self.slot();
            (slot.part.clone(), slot.owner)
        };
        PartRecord {
            path: &self.part_record,
            part: &part,
            acked: &self.acked,
            uid: owner,
        }
        .save()
        .await
    }
}

impl RemoteWrite for Writer {
    fn offset(&self) -> u64 {
        self.offset.load(Ordering::Relaxed)
    }

    fn chunk(&self) -> u32 {
        self.sftp.write_len
    }

    fn tail(&self, from: u64, to: u64) -> BoxFuture<'_, Option<Vec<u8>>> {
        let part = self.slot().part.clone();
        Box::pin(async move { read_remote(&self.sftp, &part, from, to).await })
    }

    fn restart(&self) -> BoxFuture<'_, Result<(), SftpError>> {
        Box::pin(async move {
            let (old, handle) = {
                let slot = self.slot();
                (slot.part.clone(), slot.handle.clone())
            };
            let _ = self.sftp.raw.close(handle.as_str()).await;
            // The old part file goes before its record is replaced; if it
            // cannot, the record stays and the error is the copy's.
            if is_part_name(&old, &self.job.to) {
                remove_part(&self.sftp, &old).await?;
            }
            let (part, handle, _, owner) = fresh_part(
                &self.sftp,
                (&self.job.to, self.job.owner),
                &self.record,
                &self.part_record,
                &self.now,
            )
            .await?;
            *self.slot() = Slot {
                part,
                handle,
                owner,
            };
            self.offset.store(0, Ordering::Relaxed);
            self.acked.store(0, Ordering::Relaxed);
            *self.hashing() = Hashing::from(0);
            Ok(())
        })
    }

    fn feed(&self, at: u64, data: &[u8]) {
        self.hashing().feed(at, data);
    }

    fn write(&self, offset: u64, data: Vec<u8>) -> BoxFuture<'_, Result<(), SftpError>> {
        let handle = self.slot().handle.clone();
        Box::pin(async move {
            self.sftp
                .raw
                .write(handle, offset, data)
                .await
                .map(drop)
                .map_err(server_error)
        })
    }

    fn acked(&self, upto: u64) {
        self.acked.fetch_max(upto, Ordering::Relaxed);
    }

    fn checkpoint(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            let _ = self.save().await;
        })
    }

    fn finish(&self, meta: CopyMeta) -> BoxFuture<'_, Result<(), SftpError>> {
        self.finish_until(meta, None)
    }

    fn finish_until(
        &self,
        meta: CopyMeta,
        stop: Option<watch::Receiver<()>>,
    ) -> BoxFuture<'_, Result<(), SftpError>> {
        Box::pin(async move {
            let (part, handle) = {
                let slot = self.slot();
                (slot.part.clone(), slot.handle.clone())
            };
            // The target as it is now, not as it was when the copy opened.
            let current = target_state(
                self.sftp
                    .raw
                    .lstat(self.job.to.as_str())
                    .await
                    .map(|a| a.attrs),
                self.job.overwrite,
            )?;
            if (!self.job.overwrite && current.is_some())
                || !approval_matches(self.approval, current.as_ref())
            {
                return self.conflict(&part, &handle).await;
            }
            // Replacing captures the old file with a no-replace move, then
            // publishes the already uploaded part with another no-replace
            // move. An approved file is hashed before capture, while its
            // public name is still present; capture checks the same native
            // identity and version. Only fixed-size metadata checks happen
            // between the moves, so the missing-name interval does not grow
            // with the old file. A crash leaves the original under its
            // journaled `.tauminus-old-` name for the next connection.
            let mut aside = None;
            let mut judged_by = None;
            if !self.interactive && self.job.overwrite && current.is_some() {
                self.sftp
                    .require_exclusive_publication(&self.job.to, EntryKind::File)
                    .await?;
            }
            if self.job.overwrite && current.is_some() {
                if current.as_ref().is_some_and(FileAttributes::is_dir) {
                    return Err(SftpError::Server(format!(
                        "{} is a folder, and a copy does not replace a folder",
                        self.job.to
                    )));
                }
                let proof = if let Some(approval) = self.approval {
                    // Earlier markers go before the comparison and the swap
                    // record: a refusal here has changed nothing to recover.
                    self.sftp
                        .clear_owned_move_markers(
                            &self.job.to,
                            &tauminus_app::ports::SftpMoveMarkers::for_copy(&self.job),
                        )
                        .await?;
                    let Some(proof) = self.version_proof(&self.job.to, approval).await? else {
                        return self.conflict(&part, &handle).await;
                    };
                    Some(proof)
                } else {
                    None
                };
                let name = aside_name(&self.job.to);
                self.origin
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone_from(&proof);
                // The swap is written down before the target moves: a
                // reply that is lost after the server did it must not leave
                // the original with nothing that names it.
                write_swap(
                    &self.swap_path(),
                    &Swap {
                        exclusive: self.interactive,
                        state: SwapState::Moved,
                        // Written again with the proof once the part file
                        // has its final mode and time.
                        proof: None,
                        origin: self.origin_proof(),
                        host: Some(self.job.to_host.clone()),
                        login: self.job.to_login.clone(),
                        target: self.job.to.clone(),
                        aside: name.clone(),
                    },
                )
                .await?;
                let captured = self.capture_original(&name, proof.as_deref()).await;
                match captured {
                    Ok(()) => {
                        judged_by = self.judge_aside(&name).await?;
                        aside = Some(name);
                    }
                    // Gone meanwhile: nothing was moved.
                    Err(
                        MoveError::NotMoved(SftpError::Changed)
                        | MoveError::Other(SftpError::Changed),
                    ) => {
                        self.clear_swap().await;
                        if self.interactive || self.approval.is_some() {
                            return self.conflict(&part, &handle).await;
                        }
                    }
                    // The original kept its name: there is nothing to recover.
                    Err(MoveError::NotMoved(error)) => {
                        self.clear_swap().await;
                        return Err(error);
                    }
                    // Maybe done, maybe not: the record stays for the next
                    // try to settle.
                    Err(MoveError::Other(error)) => return Err(error),
                }
            }
            let mode = copy_mode(meta.mode, judged_by);
            let published = Box::pin(self.publish(
                &part,
                &handle,
                mode,
                &meta,
                aside.as_deref(),
                stop.as_ref(),
            ))
            .await;
            let part = (part.as_str(), handle.as_str());
            Box::pin(self.settle(published, aside, part)).await
        })
    }

    fn warning(&self) -> Option<String> {
        self.note.get().cloned()
    }

    fn abort(&self, keep: bool) -> BoxFuture<'_, ()> {
        Box::pin(async move {
            if self.ended.load(Ordering::Relaxed) {
                return;
            }
            let (part, handle) = {
                let slot = self.slot();
                (slot.part.clone(), slot.handle.clone())
            };
            let _ = self.sftp.raw.close(handle.as_str()).await;
            if keep {
                // A resume starts where every byte before is known written.
                let _ = self.save().await;
            } else {
                // Nothing will come back for it: leave no partial file. One
                // that cannot be removed keeps its records, for a later
                // discard.
                if self.drop_part(&part).await.is_err() {
                    let _ = self.save().await;
                }
            }
        })
    }
}

/// Name part of a file a copy moved aside while it replaces it.
const OLD: &str = ".tauminus-old";

/// Longest file name SFTP servers take.
const MAX_NAME: usize = 255;

/// Where a file that a copy replaces is kept while it runs: its own name
/// and a tag, or, when that would be too long a name, a short one in the
/// same folder.
fn aside_name(target: &str) -> String {
    aside_with_tag(target, tag())
}

fn aside_with_tag(target: &str, tag: u64) -> String {
    let (folder, base) = target.rsplit_once('/').unwrap_or((".", target));
    let suffix = format!("{OLD}-{tag:016x}");
    if base.len() + suffix.len() > MAX_NAME {
        let folder = if folder.is_empty() { "/" } else { folder };
        return remote_join(folder, &suffix);
    }
    format!("{target}{suffix}")
}

/// How far a swap got. `Moved` is written before the target moves aside;
/// `Published` only after the part file was renamed to the target, which is
/// the one proof that this swap made the file now at the target. If the
/// rewrite is lost the state stays `Moved`, which errs on the safe side: the
/// original is kept and the next try reports it. A Replace of the user is over
/// once the file is in place, so only records of earlier versions say
/// `Published` of one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SwapState {
    Moved,
    Published,
}

/// A swap in progress, kept in the state folder so one that a lost
/// connection cut short is settled on the next try, and the original is
/// never taken for an absent file.
struct Swap {
    exclusive: bool,
    state: SwapState,
    /// The finished part file's digest and attributes, written after its
    /// mode and time are set and before the rename that publishes it. It
    /// tells a copy published but not recorded as such from a file with
    /// other attributes, which only chooses what the user is told. `None`
    /// before that point, and when the part file's bytes are not all known
    /// (a continued part file) or the server left out an attribute.
    proof: Option<Proof>,
    /// Native fingerprint of the captured original, persisted before capture.
    origin: Option<String>,
    /// The destination's login fingerprint: a swap of another is not ours.
    host: Option<String>,
    login: String,
    target: String,
    aside: String,
}

const SWAP_VERSION: &str = "tauminus-swap 5";
const STANDARD_SWAP: &str = "tauminus-swap 6";
const EXCLUSIVE_SWAP: &str = "tauminus-exclusive-swap 6";

/// The file a swap publishes: its bytes (SHA-256) and the attributes the
/// server reported for the finished part file. A target with all these
/// attributes is taken for it, which only decides what the user is told.
/// The digest is recorded and not compared.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Proof {
    size: u64,
    digest: [u8; 32],
    /// Permission bits, special bits included (`& 0o7777`).
    mode: u32,
    uid: u32,
    gid: u32,
    mtime: u32,
}

impl Proof {
    /// The proof of a regular file with `attrs` and `digest`, or `None`
    /// when the server left out any attribute it is judged by.
    fn of(attrs: &FileAttributes, digest: [u8; 32]) -> Option<Self> {
        let permissions = attrs.permissions?;
        (permissions & 0o170_000 == 0o100_000).then_some(())?;
        Some(Self {
            size: attrs.size?,
            digest,
            mode: permissions & 0o7777,
            uid: attrs.uid?,
            gid: attrs.gid?,
            mtime: attrs.mtime?,
        })
    }

    /// Whether `attrs` (from `lstat`) are a regular file with every
    /// attribute of this proof. Nothing is read.
    fn matches(&self, attrs: &FileAttributes) -> bool {
        attrs
            .permissions
            .is_some_and(|p| p & 0o170_000 == 0o100_000 && p & 0o7777 == self.mode)
            && attrs.size == Some(self.size)
            && attrs.uid == Some(self.uid)
            && attrs.gid == Some(self.gid)
            && attrs.mtime == Some(self.mtime)
    }

    fn line(&self) -> String {
        format!(
            "{} {} {} {} {} {}",
            self.size,
            data_encoding::HEXLOWER.encode(&self.digest),
            self.mode,
            self.uid,
            self.gid,
            self.mtime
        )
    }

    fn parse(line: &str) -> Option<Self> {
        let fields: Vec<&str> = line.split(' ').collect();
        let [size, digest, mode, uid, gid, mtime] = fields[..] else {
            return None;
        };
        let digest = data_encoding::HEXLOWER.decode(digest.as_bytes()).ok()?;
        Some(Self {
            size: size.parse().ok()?,
            digest: digest.try_into().ok()?,
            mode: mode.parse().ok()?,
            uid: uid.parse().ok()?,
            gid: gid.parse().ok()?,
            mtime: mtime.parse().ok()?,
        })
    }
}

async fn write_swap(path: &Path, swap: &Swap) -> Result<(), SftpError> {
    let hex = |text: &str| data_encoding::HEXLOWER.encode(text.as_bytes());
    let text = format!(
        "{}\n{}\n{}\n{}\n{}\n{}\n",
        match (swap.exclusive, swap.host.is_some(), swap.origin.is_some()) {
            (true, true, true) => "tauminus-exclusive-swap 8",
            (false, true, true) => "tauminus-swap 8",
            (true, true, false) => "tauminus-exclusive-swap 7",
            (false, true, false) => "tauminus-swap 7",
            (true, false, _) => EXCLUSIVE_SWAP,
            (false, false, _) => STANDARD_SWAP,
        },
        match swap.state {
            SwapState::Moved => "moved",
            SwapState::Published => "published",
        },
        swap.proof.map_or_else(|| "-".to_owned(), |p| p.line()),
        hex(&swap.login),
        hex(&swap.target),
        hex(&swap.aside),
    );
    let text = if let Some(host) = &swap.host {
        format!("{}{}\n", text, hex(host))
    } else {
        text
    };
    let text = if let Some(origin) = &swap.origin {
        format!("{}{}\n", text, hex(origin))
    } else {
        text
    };
    let next = with_suffix(path, ".next");
    remove_if_file(&next).await?;
    let mut file = create_private(&next).await?;
    tokio::io::AsyncWriteExt::write_all(&mut file, text.as_bytes()).await?;
    file.sync_all().await?;
    drop(file);
    tokio::fs::rename(&next, path).await?;
    let dir = path.parent().ok_or(SftpError::Changed)?.to_owned();
    tokio::task::spawn_blocking(move || tauminus_pty::transfer_recovery::sync_directory(&dir))
        .await
        .map_err(std::io::Error::other)??;
    Ok(())
}

/// The error for a record that cannot be trusted: it is kept, named, and
/// the destination is not touched.
fn bad_swap(path: &Path, why: &str) -> SftpError {
    SftpError::Server(format!(
        "the record of a file replacement at {} {why}; it was kept, and the copy \
         stops until it is dealt with",
        path.display()
    ))
}

/// Both names must belong to the same directory and the saved original must
/// have the exact generated prefix and random suffix of this destination.
fn valid_aside(target: &str, aside: &str) -> bool {
    let Some((_, suffix)) = aside.rsplit_once('-') else {
        return false;
    };
    if target.is_empty() || target.ends_with('/') || target.contains('\0') || suffix.len() != 16 {
        return false;
    }
    u64::from_str_radix(suffix, 16).is_ok_and(|tag| aside_with_tag(target, tag) == aside)
}

/// An offline display of a recorded swap. No remote path has been opened or verified by this read.
#[derive(Debug)]
pub struct RemoteSwapInfo {
    pub host: Option<String>,
    pub login: String,
    pub destination: String,
    pub original: String,
    pub published: bool,
}

/// Reads a journal made by this adapter. A legacy journal can be attributed
/// only by matching the hash of its destination and a known saved host.
pub fn read_remote_swap_info(
    path: &Path,
    known_hosts: &[String],
) -> Result<Option<RemoteSwapInfo>, SftpError> {
    let Some(swap) = read_swap_file(path)? else {
        return Ok(None);
    };
    if !valid_aside(&swap.target, &swap.aside) {
        return Err(bad_swap(
            path,
            "has inconsistent original and destination paths",
        ));
    }
    let filename = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    let Some(hash) = filename.strip_suffix(".copy.swap") else {
        return Err(bad_swap(path, "has an unexpected filename"));
    };
    if hash.len() != 64 || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(bad_swap(path, "has an unexpected filename"));
    }
    let matches = |host: &str| {
        filename.strip_suffix(".swap") == Some(copy_record_name(host, &swap.target).as_str())
    };
    let host = match swap.host {
        Some(host) if matches(&host) => Some(host),
        Some(_) => {
            return Err(bad_swap(
                path,
                "does not match its saved host and destination",
            ));
        }
        None => {
            // Older records lack the host ID. Bound the work of identifying one,
            // even with many saved hosts and a long UTF-8 path. The historical
            // recovery paths can still be displayed when the host is unknown.
            let mut remaining = 512_usize * 1024;
            known_hosts
                .iter()
                .take_while(|host| {
                    let Some(next) = remaining.checked_sub(host.len() + swap.target.len() + 6)
                    else {
                        return false;
                    };
                    remaining = next;
                    true
                })
                .find(|host| matches(host))
                .cloned()
        }
    };
    Ok(Some(RemoteSwapInfo {
        host,
        login: swap.login,
        destination: swap.target,
        original: swap.aside,
        published: matches!(swap.state, SwapState::Published),
    }))
}

/// The record, or `None` only when it is confirmed missing. Every other
/// failure to open, read, parse or accept it is an error.
async fn read_swap(path: &Path) -> Result<Option<Swap>, SftpError> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || read_swap_file(&path))
        .await
        .map_err(std::io::Error::other)?
}

fn valid_origin_proof(proof: &str) -> bool {
    if proof.len() > 1024 {
        return false;
    }
    let Some(bytes) = data_encoding::HEXLOWER.decode(proof.as_bytes()).ok() else {
        return false;
    };
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return false;
    };
    let Some(fields) = value.as_array().filter(|fields| fields.len() == 5) else {
        return false;
    };
    fields[0]
        .as_str()
        .and_then(|id| id.split_once(':'))
        .is_some_and(|(device, inode)| {
            [device, inode].into_iter().all(|part| {
                !part.is_empty()
                    && part.len() <= 16
                    && part.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
        })
}

fn read_swap_file(path: &Path) -> Result<Option<Swap>, SftpError> {
    let bytes = match tauminus_pty::transfer_recovery::read_journal(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(bad_swap(path, &format!("cannot be read ({e})"))),
    };
    let text = std::str::from_utf8(&bytes).map_err(|_| bad_swap(path, "is not valid UTF-8"))?;
    let mut lines = text.lines();
    // Previous records did not distinguish interactive swaps. Recovery must
    // protect a late arrival when settling one, including through Discard.
    let (exclusive, has_host, has_origin) = match lines.next() {
        Some("tauminus-exclusive-swap 8") => (true, true, true),
        Some("tauminus-swap 8") => (false, true, true),
        Some("tauminus-exclusive-swap 7") => (true, true, false),
        Some("tauminus-swap 7") => (false, true, false),
        Some(EXCLUSIVE_SWAP | SWAP_VERSION) => (true, false, false),
        Some(STANDARD_SWAP) => (false, false, false),
        _ => return Err(bad_swap(path, "is of an unknown version or damaged")),
    };
    let state = match lines.next() {
        Some("moved") => SwapState::Moved,
        Some("published") => SwapState::Published,
        _ => return Err(bad_swap(path, "has no known state")),
    };
    let proof = match lines.next() {
        Some("-") => None,
        Some(text) => {
            let Some(proof) = Proof::parse(text) else {
                return Err(bad_swap(path, "has a damaged proof"));
            };
            Some(proof)
        }
        None => return Err(bad_swap(path, "is damaged")),
    };
    let mut field = || {
        let bytes = data_encoding::HEXLOWER
            .decode(lines.next()?.as_bytes())
            .ok()?;
        String::from_utf8(bytes).ok()
    };
    let (Some(login), Some(target), Some(aside)) = (field(), field(), field()) else {
        return Err(bad_swap(path, "is damaged"));
    };
    let host = if has_host {
        Some(
            field()
                .filter(|h| !h.is_empty())
                .ok_or_else(|| bad_swap(path, "has no saved host"))?,
        )
    } else {
        None
    };
    let origin = if has_origin {
        Some(
            field()
                .filter(|proof| valid_origin_proof(proof))
                .ok_or_else(|| bad_swap(path, "has a damaged original identity"))?,
        )
    } else {
        None
    };
    if lines.next().is_some() {
        return Err(bad_swap(path, "has unexpected fields"));
    }
    Ok(Some(Swap {
        exclusive,
        state,
        proof,
        origin,
        host,
        login,
        target,
        aside,
    }))
}

/// The swap record of the target of `job`.
fn swap_record(job: &HostCopy) -> PathBuf {
    with_suffix(
        &job.state.join(copy_record_name(&job.to_host, &job.to)),
        ".swap",
    )
}

fn restore_error(error: SftpError, aside: &str, target: &str) -> SftpError {
    match error {
        error @ (SftpError::Closed | SftpError::PublicationIncomplete(_)) => error,
        other => SftpError::Server(format!(
            "{other}. Restore from {aside} to {target} was not confirmed. Check both paths before retrying."
        )),
    }
}

async fn verify_retained_original(
    sftp: &Sftp,
    job: &HostCopy,
    swap: &Swap,
) -> Result<(), SftpError> {
    if let Some(proof) = &swap.origin {
        sftp.verify_original(
            &swap.aside,
            &swap.target,
            proof,
            &tauminus_app::ports::SftpMoveMarkers::for_copy(job),
        )
        .await
        .map_err(|error| restore_error(error, &swap.aside, &swap.target))?;
    }
    Ok(())
}

/// Settles a swap an earlier try left in the state folder, before anything
/// looks at the target. The file moved aside goes back when the target is
/// empty and the copy never was there, so the next try judges the original and
/// never an absent path. In every other case where the old file is still
/// aside, nothing is touched and the error names it: since the try that moved
/// it ended, anyone may have edited it or saved another file under its name.
/// The record goes once the user has dealt with that file. A record that
/// cannot be read or understood stops the copy before the destination is
/// touched and is kept. Lookups that fail keep the record (and a lost link
/// is [`SftpError::Closed`], so the queue tries again).
pub(super) async fn reconcile_swap(
    sftp: &Sftp,
    job: &HostCopy,
    interactive: bool,
) -> Result<(), SftpError> {
    let path = swap_record(job);
    let Some(swap) = read_swap(&path).await? else {
        return Ok(());
    };
    // A record of another account's swap, or one whose aside name is not
    // one a copy gives, is not acted on, and not dropped either.
    if swap.target != job.to
        || swap.login != job.to_login
        || swap.host.as_ref().is_some_and(|h| *h != job.to_host)
        || !valid_aside(&swap.target, &swap.aside)
    {
        return Err(bad_swap(&path, "is not for this destination"));
    }
    let look = |name: String| async move {
        target_state(sftp.raw.lstat(name.as_str()).await.map(|a| a.attrs), false)
    };
    let target = look(swap.target.clone()).await?;
    let aside = look(swap.aside.clone()).await?;
    let done = || async {
        let _ = remove_if_file(&path).await;
    };
    if target.is_some() && aside.is_some() {
        verify_retained_original(sftp, job, &swap).await?;
    }
    match (target.is_some(), aside.is_some()) {
        // The copy was in place and is gone since. The file aside may not be
        // the original any more, so it is not for us to move.
        (false, true) if swap.state == SwapState::Published => Err(copy_is_gone(&swap)),
        // The original is aside and the target is empty: put it back.
        (false, true) => {
            if interactive || swap.exclusive {
                if let Some(proof) = &swap.origin {
                    sftp.move_original(
                        &swap.aside,
                        &swap.target,
                        proof,
                        &tauminus_app::ports::SftpMoveMarkers::for_copy(job),
                    )
                    .await
                    .map_err(|error| restore_error(error, &swap.aside, &swap.target))?;
                    done().await;
                    return Ok(());
                }
                sftp.move_exclusive(
                    &swap.aside,
                    &swap.target,
                    &tauminus_app::ports::SftpMoveMarkers::for_copy(job),
                )
                .await
                .map_err(|error| restore_error(error, &swap.aside, &swap.target))?;
                done().await;
                return Ok(());
            }
            // The target was empty at the look, and only a rename that
            // fails on an existing file keeps it from replacing one that
            // appeared since. The swap was made on a server whose rename
            // does; one that changed since is not trusted to.
            if !rename_refuses_existing(sftp, &swap.target, EntryKind::File).await? {
                return Err(SftpError::Server(format!(
                    "the file a copy was to replace is kept as {aside}, and was not put back \
                     at {target} because this server's rename replaces files; move it back \
                     if {target} is still empty",
                    aside = swap.aside,
                    target = swap.target
                )));
            }
            match sftp
                .raw
                .rename(swap.aside.as_str(), swap.target.as_str())
                .await
            {
                Ok(_) => done().await,
                Err(error) => {
                    // Something took the target meanwhile: it is not ours.
                    if look(swap.target.clone()).await?.is_some() {
                        return Err(kept_aside(&swap));
                    }
                    return Err(server_error(error));
                }
            }
            Ok(())
        }
        (true, true) => match swap.state {
            SwapState::Published => Err(done_but_kept(&swap)),
            // The publish may have succeeded with the record of it lost: a
            // target with every attribute of the finished part file is
            // taken for it. That decides only what the user is told, so
            // its bytes are not read.
            SwapState::Moved => {
                let ours = target
                    .zip(swap.proof)
                    .is_some_and(|(attrs, proof)| proof.matches(&attrs));
                Err(if ours {
                    done_but_kept(&swap)
                } else {
                    kept_aside(&swap)
                })
            }
        },
        // Neither is there. When their folder is not there either, as with a
        // disk that is not mounted yet, that says nothing about them, and the
        // record is all that names the original.
        (false, false) if look(folder_of(&swap.target).to_owned()).await?.is_none() => {
            Err(SftpError::Server(format!(
                "the folder of {target} is not there. The file that an earlier transfer was to \
                 replace may be in it as {aside}. Try again once the folder is back",
                target = swap.target,
                aside = swap.aside
            )))
        }
        // Nothing aside: the swap was settled, or never moved anything.
        (_, false) => {
            done().await;
            Ok(())
        }
    }
}

/// The folder that holds `path`.
fn folder_of(path: &str) -> &str {
    match path.rsplit_once('/') {
        Some(("", _)) => "/",
        Some((folder, _)) => folder,
        None => ".",
    }
}

/// The copy was in place and is gone, and the file it replaced is left.
fn copy_is_gone(swap: &Swap) -> SftpError {
    SftpError::Server(format!(
        "an earlier transfer put the new file at {target}, where nothing is now. The file it \
         replaced is still there as {aside}, and it may have changed since. Move it back to \
         {target} or give it another name, or delete it if you do not need it. Then try again",
        target = swap.target,
        aside = swap.aside
    ))
}

/// The copy was put in place, and the file it replaced is still beside it.
/// Neither is known to be as it was then.
fn done_but_kept(swap: &Swap) -> SftpError {
    let put = match swap.state {
        SwapState::Published => "put",
        // Only its attributes say so.
        SwapState::Moved => "seems to have put",
    };
    SftpError::Server(format!(
        "an earlier try {put} the new file at {target}. The file it replaced is still there as \
         {aside}. Either may have changed since, so nothing was deleted. Check {target}: if it is \
         the file you want, delete {aside} or give it another name; if not, move {aside} back to \
         {target}. Until then no transfer replaces {target}",
        target = swap.target,
        aside = swap.aside
    ))
}

fn kept_aside(swap: &Swap) -> SftpError {
    SftpError::Server(format!(
        "a file is at {target} that this copy cannot prove it made; the file it was to \
         replace is kept as {aside}. Check {target}: if it is the file you want, delete \
         {aside}; if not, move {aside} back to {target}. Then try again",
        target = swap.target,
        aside = swap.aside
    ))
}

fn tag() -> u64 {
    use rand::RngExt;
    rand::rng().random()
}

pub(in crate::sftp) fn is_absent(error: &russh_sftp::client::error::Error) -> bool {
    use russh_sftp::client::error::Error as RawError;
    matches!(error, RawError::Status(s) if s.status_code == russh_sftp::protocol::StatusCode::NoSuchFile)
}

impl Sftp {
    /// Publication needs an exclusive rename even when the destination was empty.
    pub(in crate::sftp) async fn require_exclusive_publication(
        &self,
        target: &str,
        kind: EntryKind,
    ) -> Result<(), SftpError> {
        if rename_refuses_existing(self, target, kind).await? {
            Ok(())
        } else {
            Err(SftpError::Server(
                "The server does not support exclusive rename for this transfer.".into(),
            ))
        }
    }
}

/// Whether this server's `rename` fails when its destination exists, tried
/// on two new entries of the same kind beside the target and removed again.
async fn rename_refuses_existing(
    sftp: &Sftp,
    target: &str,
    kind: EntryKind,
) -> Result<bool, SftpError> {
    // Short names in the target's folder, not derived from its name: a
    // long file name leaves no room to add to it.
    let tag = u32::try_from(tag() & 0xffff_ffff).unwrap_or_default();
    let folder = remote_parent(target).unwrap_or(".");
    let (a, b) = (
        remote_join(folder, &format!(".tmp-{tag:08x}")),
        remote_join(folder, &format!(".tmp-{tag:08x}b")),
    );
    let mut made = Vec::new();
    let mut outcome = Ok(false);
    for name in [&a, &b] {
        let created = if kind == EntryKind::Dir {
            sftp.raw
                .mkdir(
                    name.as_str(),
                    FileAttributes {
                        permissions: Some(0o700),
                        ..FileAttributes::default()
                    },
                )
                .await
                .map(drop)
        } else {
            match sftp
                .raw
                .open(
                    name.as_str(),
                    OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                    FileAttributes {
                        permissions: Some(0o600),
                        ..FileAttributes::default()
                    },
                )
                .await
            {
                Ok(opened) => {
                    made.push(name.clone());
                    sftp.raw.close(opened.handle.as_str()).await.map(drop)
                }
                Err(error) => Err(error),
            }
        };
        match created {
            Ok(()) if kind == EntryKind::Dir => made.push(name.clone()),
            Ok(()) => {}
            Err(error) => {
                outcome = Err(server_error(error));
                break;
            }
        }
    }
    if outcome.is_ok() {
        outcome = match sftp.raw.rename(a.as_str(), b.as_str()).await {
            Ok(_) => Ok(false),
            // SFTP v3 reports an occupied basename as generic FAILURE. A
            // lost reply or a failed probe cannot establish exclusivity.
            Err(russh_sftp::client::error::Error::Status(status))
                if status.status_code == russh_sftp::protocol::StatusCode::Failure =>
            {
                match sftp.raw.lstat(a.as_str()).await {
                    Ok(_) => sftp
                        .raw
                        .lstat(b.as_str())
                        .await
                        .map(|_| true)
                        .map_err(server_error),
                    Err(error) => Err(server_error(error)),
                }
            }
            Err(error) => Err(server_error(error)),
        };
    }
    for name in &made {
        if kind == EntryKind::Dir {
            let _ = sftp.raw.rmdir(name.as_str()).await;
        } else {
            let _ = sftp.raw.remove(name.as_str()).await;
        }
    }
    outcome
}

/// Whether the permission bits a server reports for the part file (all of
/// them: setuid, setgid and sticky too) are within `requested`.
fn check_mode(actual: Option<u32>, requested: u32) -> Result<(), SftpError> {
    let Some(actual) = actual.map(|p| p & 0o7777) else {
        return Err(SftpError::Server(format!(
            "the destination host did not confirm the file's mode, so the copy \
             (asked to be {requested:04o}) was not published"
        )));
    };
    if actual & !requested == 0 {
        return Ok(());
    }
    Err(SftpError::Server(format!(
        "the destination host would not set the file's mode to {requested:04o} \
         (it is {actual:04o}), so the copy was not published"
    )))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unconfirmed_restore_preserves_disconnect_for_queue_reconnection() {
        assert!(matches!(
            restore_error(SftpError::Closed, "/saved", "/target"),
            SftpError::Closed
        ));
        let denied = restore_error(
            SftpError::Server("permission denied".into()),
            "/saved",
            "/target",
        )
        .to_string();
        assert!(
            denied.contains("/saved")
                && denied.contains("/target")
                && denied.contains("not confirmed")
        );
        let detailed = restore_error(
            SftpError::PublicationIncomplete("the original identity changed".into()),
            "/saved",
            "/target",
        );
        assert!(
            matches!(detailed, SftpError::PublicationIncomplete(ref why) if why == "the original identity changed")
        );
    }

    #[tokio::test]
    async fn an_overwriting_rename_is_refused_for_file_and_directory_publication() {
        use russh_sftp::protocol::{Handle, Status, StatusCode};
        use russh_sftp::server::{Handler, StatusReply};
        use std::collections::HashSet;

        struct Peer(Arc<Mutex<HashSet<String>>>);
        fn ok(id: u32) -> Status {
            Status {
                id,
                status_code: StatusCode::Ok,
                error_message: String::new(),
                language_tag: String::new(),
            }
        }
        #[expect(
            clippy::unused_async_trait_impl,
            reason = "the in-memory server replies immediately"
        )]
        impl Handler for Peer {
            type Error = StatusReply;
            fn unimplemented(&self) -> StatusReply {
                StatusCode::OpUnsupported.into()
            }
            async fn open(
                &mut self,
                id: u32,
                path: String,
                flags: OpenFlags,
                _: FileAttributes,
            ) -> Result<Handle, StatusReply> {
                assert!(flags.contains(OpenFlags::EXCLUDE));
                assert!(self.0.lock().unwrap().insert(path.clone()));
                Ok(Handle { id, handle: path })
            }
            async fn close(&mut self, id: u32, _: String) -> Result<Status, StatusReply> {
                Ok(ok(id))
            }
            async fn mkdir(
                &mut self,
                id: u32,
                path: String,
                _: FileAttributes,
            ) -> Result<Status, StatusReply> {
                assert!(self.0.lock().unwrap().insert(path));
                Ok(ok(id))
            }
            async fn rename(
                &mut self,
                id: u32,
                from: String,
                to: String,
            ) -> Result<Status, StatusReply> {
                let mut entries = self.0.lock().unwrap();
                assert!(from.starts_with("/out/.tmp-") && to.starts_with("/out/.tmp-"));
                assert!(entries.remove(&from) && entries.contains(&to));
                Ok(ok(id))
            }
            async fn remove(&mut self, id: u32, path: String) -> Result<Status, StatusReply> {
                self.0.lock().unwrap().remove(&path);
                Ok(ok(id))
            }
            async fn rmdir(&mut self, id: u32, path: String) -> Result<Status, StatusReply> {
                self.remove(id, path).await
            }
        }
        let entries = Arc::new(Mutex::new(HashSet::from(["/out/other".to_owned()])));
        let (client, peer) = tokio::io::duplex(65536);
        russh_sftp::server::run(peer, Peer(entries.clone())).await;
        let sftp = Sftp::from_stream(client, None).await.unwrap();
        for kind in [EntryKind::File, EntryKind::Dir] {
            let result = sftp.require_exclusive_publication("/out/new", kind).await;
            assert!(
                matches!(result, Err(SftpError::Server(reason)) if reason.contains("exclusive rename"))
            );
            assert_eq!(
                *entries.lock().unwrap(),
                HashSet::from(["/out/other".to_owned()])
            );
        }
    }

    fn status(code: russh_sftp::protocol::StatusCode) -> russh_sftp::client::error::Error {
        russh_sftp::client::error::Error::Status(russh_sftp::protocol::Status {
            id: 1,
            status_code: code,
            error_message: String::new(),
            language_tag: String::new(),
        })
    }

    #[test]
    fn a_digest_covers_exactly_the_bytes_fed_from_offset_zero() {
        let whole: [u8; 32] = Sha256::digest(b"abcdef").into();
        let mut hashing = Hashing::from(0);
        hashing.feed(0, b"abc");
        assert_eq!(hashing.digest(6), None, "not all of it yet");
        hashing.feed(3, b"def");
        assert_eq!(hashing.digest(6), Some(whole));
        assert_eq!(hashing.digest(7), None, "a size it was not fed");
        // A gap, or a repeat, drops it for good.
        let mut gap = Hashing::from(0);
        gap.feed(0, b"abc");
        gap.feed(4, b"ef");
        gap.feed(3, b"def");
        assert_eq!(gap.digest(6), None);
        // A continued part file: its prefix was never fed.
        let mut continued = Hashing::from(3);
        continued.feed(3, b"def");
        assert_eq!(continued.digest(6), None);
        // Restarted at 0, it is whole again.
        let mut restarted = Hashing::from(0);
        restarted.feed(0, b"abcdef");
        assert_eq!(restarted.digest(6), Some(whole));
        assert_eq!(Hashing::from(0).digest(0), Some(Sha256::digest(b"").into()));
    }

    fn file(mode: u32) -> FileAttributes {
        FileAttributes {
            size: Some(6),
            uid: Some(1000),
            gid: Some(1001),
            permissions: Some(0o100_000 | mode),
            mtime: Some(42),
            ..FileAttributes::default()
        }
    }

    #[test]
    fn a_proof_needs_every_attribute_and_matches_only_all_of_them() {
        let digest = [7; 32];
        let proof = Proof::of(&file(0o600), digest).unwrap();
        assert_eq!(Proof::parse(&proof.line()), Some(proof));
        assert!(proof.matches(&file(0o600)));
        let differs: [(&str, FileAttributes); 6] = [
            ("mode", file(0o640)),
            ("setuid", file(0o4600)),
            (
                "size",
                FileAttributes {
                    size: Some(7),
                    ..file(0o600)
                },
            ),
            (
                "uid",
                FileAttributes {
                    uid: Some(0),
                    ..file(0o600)
                },
            ),
            (
                "gid",
                FileAttributes {
                    gid: Some(0),
                    ..file(0o600)
                },
            ),
            (
                "mtime",
                FileAttributes {
                    mtime: Some(43),
                    ..file(0o600)
                },
            ),
        ];
        for (what, attrs) in differs {
            assert!(!proof.matches(&attrs), "{what}");
        }
        let link = FileAttributes {
            permissions: Some(0o120_600),
            ..file(0o600)
        };
        assert!(!proof.matches(&link), "a link");
        assert_eq!(Proof::of(&link, digest), None, "only a regular file");
        let missing: [FileAttributes; 5] = [
            FileAttributes {
                size: None,
                ..file(0o600)
            },
            FileAttributes {
                uid: None,
                ..file(0o600)
            },
            FileAttributes {
                gid: None,
                ..file(0o600)
            },
            FileAttributes {
                mtime: None,
                ..file(0o600)
            },
            FileAttributes {
                permissions: None,
                ..file(0o600)
            },
        ];
        for attrs in missing {
            assert_eq!(Proof::of(&attrs, digest), None);
            assert!(!proof.matches(&attrs));
        }
        assert_eq!(Proof::parse("6 07 384 1000 1001"), None, "a field short");
    }

    #[test]
    fn only_a_confirmed_absence_is_an_absent_target() {
        use russh_sftp::protocol::StatusCode;
        assert!(matches!(
            target_state(Err(status(StatusCode::NoSuchFile)), true),
            Ok(None)
        ));
        // Any other failed lookup is the lookup's own: nothing is replaced.
        for code in [
            StatusCode::PermissionDenied,
            StatusCode::Failure,
            StatusCode::ConnectionLost,
        ] {
            assert!(target_state(Err(status(code)), true).is_err(), "{code:?}");
            assert!(target_state(Err(status(code)), false).is_err(), "{code:?}");
        }
        let timeout = target_state(Err(russh_sftp::client::error::Error::Timeout), true);
        assert!(matches!(timeout, Err(SftpError::Closed)), "{timeout:?}");
        // What is there must say its permissions before it is replaced.
        let silent = FileAttributes::default();
        let Err(SftpError::Server(why)) = target_state(Ok(silent.clone()), true) else {
            panic!("a target without permissions must be refused");
        };
        assert!(why.contains("mode"), "{why}");
        assert!(matches!(target_state(Ok(silent), false), Ok(Some(_))));
        let known = FileAttributes {
            permissions: Some(0o100_600),
            ..FileAttributes::default()
        };
        assert!(matches!(target_state(Ok(known), true), Ok(Some(_))));
    }

    #[test]
    fn the_mode_must_be_confirmed_and_no_wider_than_asked() {
        assert!(check_mode(Some(0o600), 0o600).is_ok());
        assert!(
            check_mode(Some(0o100_400), 0o644).is_ok(),
            "the file type is not a mode"
        );
        assert!(check_mode(Some(0o400), 0o644).is_ok(), "narrower is fine");
        // Wider, by a permission bit or by a special bit.
        assert!(check_mode(Some(0o600), 0o400).is_err());
        assert!(check_mode(Some(0o4600), 0o600).is_err(), "setuid is wider");
        assert!(check_mode(Some(0o2600), 0o600).is_err(), "setgid is wider");
        assert!(check_mode(Some(0o1600), 0o600).is_err(), "sticky is wider");
        assert!(check_mode(Some(0o4600), 0o4755).is_ok());
        // No report: nothing is assumed.
        let Err(SftpError::Server(why)) = check_mode(None, 0o600) else {
            panic!("an omitted mode must fail");
        };
        assert!(why.contains("did not confirm"), "{why}");
    }
}

#[cfg(test)]
mod startup_recovery {
    use super::*;

    #[tokio::test]
    async fn a_captured_original_identity_survives_recovery_serialization() {
        let state = std::env::temp_dir().join(format!(
            "tauminus-origin-record-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir(&state).unwrap();
        let path = state.join("original.swap");
        let origin = data_encoding::HEXLOWER.encode(br#"["1:2",33188,8,1,1]"#);
        let swap = Swap {
            exclusive: true,
            state: SwapState::Moved,
            proof: None,
            origin: Some(origin.clone()),
            host: Some("saved-host".into()),
            login: "account".into(),
            target: "/folder/target".into(),
            aside: aside_name("/folder/target"),
        };
        write_swap(&path, &swap).await.unwrap();
        assert_eq!(read_swap_file(&path).unwrap().unwrap().origin, Some(origin));
        let invalid = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .take(7)
            .collect::<Vec<_>>()
            .join("\n");
        std::fs::write(&path, invalid).unwrap();
        assert!(
            read_swap_file(&path).is_err(),
            "version 8 cannot silently lose its original proof"
        );
        std::fs::remove_dir_all(state).unwrap();
    }

    #[tokio::test]
    async fn startup_reads_confirmed_and_unconfirmed_legacy_and_current_swaps_without_a_server() {
        let state =
            std::env::temp_dir().join(format!("tauminus-recovery-{:016x}", rand::random::<u64>()));
        std::fs::create_dir(&state).unwrap();
        let to = "/home/dev/report";
        let host = "saved-host";
        let original = aside_name(to);
        let path = state.join(format!("{}.swap", copy_record_name(host, to)));
        for (state, confirmed) in [(SwapState::Moved, false), (SwapState::Published, true)] {
            for recorded_host in [None, Some(host.to_owned())] {
                let swap = Swap {
                    exclusive: true,
                    state,
                    proof: None,
                    origin: None,
                    host: recorded_host,
                    login: "original-account".into(),
                    target: to.into(),
                    aside: original.clone(),
                };
                write_swap(&path, &swap).await.unwrap();
                let found = read_remote_swap_info(&path, &[host.into()])
                    .unwrap()
                    .unwrap();
                assert_eq!(found.host.as_deref(), Some(host));
                assert_eq!(found.login, "original-account");
                assert_eq!(found.destination, to);
                assert_eq!(found.original, original);
                assert_eq!(found.published, confirmed);
                let without_host = read_remote_swap_info(&path, &[]).unwrap().unwrap();
                assert_eq!(without_host.host, swap.host);
            }
        }
        // Read the prior on-disk formats without using today's writer to create them.
        let hex = |value: &str| data_encoding::HEXLOWER.encode(value.as_bytes());
        for version in [
            "tauminus-swap 5",
            "tauminus-swap 6",
            "tauminus-exclusive-swap 6",
        ] {
            let bytes = format!(
                "{version}\npublished\n-\n{}\n{}\n{}\n",
                hex("original-account"),
                hex(to),
                hex(&original)
            );
            std::fs::write(&path, &bytes).unwrap();
            let report = read_remote_swap_info(&path, &[host.into()])
                .unwrap()
                .unwrap();
            assert_eq!(report.host.as_deref(), Some(host));
            assert_eq!(report.original, original);
            assert_eq!(report.destination, to);
            assert!(report.published);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), bytes);
        }
        let mut record = read_swap(&path).await.unwrap().unwrap();
        record.aside = aside_name("/other/report");
        write_swap(&path, &record).await.unwrap();
        assert!(read_remote_swap_info(&path, &[host.into()]).is_err());
        assert!(path.exists());
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir(state).unwrap();
    }
}

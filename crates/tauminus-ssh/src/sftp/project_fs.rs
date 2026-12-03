// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;

use rand::{TryRng as _, rngs::SysRng};
use russh_sftp::protocol::OpenFlags;
use tauminus_app::ports::{
    BoxFuture, EntryKind, FsError, FsStat, ProjectFs, ProjectReadHandle, ProjectStage,
    PublishTarget, RemoteEntry, SftpError,
};
use tauminus_domain::{HostPath, OsFamily, remote_join};

use super::{
    FileAttributes, InFlight, LIST_AHEAD, ListError, MAX_CHUNK, RawError, Sftp, StatusCode,
    base_name, entry, is_eof, server_error,
};

#[cfg(test)]
mod tests;

const PRIVATE_STAGE_MODE: u32 = 0o600;
const CLEANUP_TOKEN_LEN: usize = 32;

/// The filesystem operations used by the project tree and editor over SFTP.
///
/// ADR 0041 section 3 accepts same-user symlink swaps on SFTP v3. REALPATH
/// narrows the race, while FSTAT verifies the opened file's type and size.
/// The protocol has no directory-relative open or handle-relative REALPATH.
#[derive(Clone, Debug)]
pub struct SftpProjectFs(Arc<Sftp>, Option<Arc<RemoteRoot>>);

#[derive(Debug)]
struct RemoteRoot {
    original: HostPath,
    canonical: HostPath,
}

impl SftpProjectFs {
    pub(crate) fn new(sftp: Sftp) -> Self {
        Self(Arc::new(sftp), None)
    }

    fn raw_error(&self, path: &str, error: RawError) -> FsError {
        self.observe_error(map_raw_error(path, error))
    }

    fn observe_error(&self, error: FsError) -> FsError {
        if matches!(error, FsError::Disconnected(_)) {
            self.0.mark_closed();
        }
        error
    }

    async fn realpath(&self, path: &str) -> Result<String, FsError> {
        let name = self
            .0
            .raw
            .realpath(path)
            .await
            .map_err(|error| self.raw_error(path, error))?;
        if super::invalid_wire_name(self.0.take_invalid_names(name.id).as_deref(), 0) {
            return Err(FsError::Io("remote path is not valid UTF-8".into()));
        }
        name.files
            .into_iter()
            .next()
            .map(|file| file.filename)
            .ok_or_else(|| FsError::Io(format!("no path in the SFTP reply for {path}")))
    }

    async fn checked_existing(&self, path: &str) -> Result<String, FsError> {
        let Some(root) = &self.1 else {
            return Ok(path.to_owned());
        };
        let input = parse_path(path)?;
        if !input.within(&root.original) && !input.within(&root.canonical) {
            return Err(FsError::EscapesRoot);
        }
        let resolved = parse_path(&self.realpath(path).await?)?;
        if !resolved.within(&root.canonical) {
            return Err(FsError::EscapesRoot);
        }
        Ok(resolved.as_str().to_owned())
    }

    async fn checked_entry(&self, path: &str) -> Result<String, FsError> {
        let Some(root) = &self.1 else {
            return Ok(path.to_owned());
        };
        let input = parse_path(path)?;
        if input == root.canonical || input == root.original {
            return self.checked_existing(path).await;
        }
        let (parent, name) = input
            .as_str()
            .rsplit_once('/')
            .ok_or(FsError::EscapesRoot)?;
        if name.is_empty() || name == "." || name == ".." {
            return Err(FsError::EscapesRoot);
        }
        let parent = self
            .checked_existing(if parent.is_empty() { "/" } else { parent })
            .await?;
        Ok(remote_join(&parent, name))
    }

    async fn file_stat(&self, path: &str, handle: &str) -> Result<FsStat, FsError> {
        let attrs = self
            .0
            .raw
            .fstat(handle)
            .await
            .map_err(|error| self.raw_error(path, error))?
            .attrs;
        Ok(fs_stat(path, &attrs))
    }

    async fn open_regular(&self, path: &str, flags: OpenFlags) -> Result<SftpRead, FsError> {
        let path = self.checked_existing(path).await?;
        let pre = self
            .0
            .raw
            .stat(&path)
            .await
            .map_err(|error| self.raw_error(&path, error))?
            .attrs;
        if entry(base_name(&path).to_owned(), &pre).kind != EntryKind::File {
            return Err(FsError::NotAFile(path));
        }
        let handle = self
            .open_file(&path, flags, FileAttributes::default())
            .await?;
        let opened = SftpRead {
            fs: self.clone(),
            path,
            handle: Some(handle),
        };
        if opened.stat().await?.entry.kind != EntryKind::File {
            return Err(FsError::NotAFile(opened.path.clone()));
        }
        Ok(opened)
    }

    async fn resolve_missing_kinds(
        &self,
        dir: &str,
        checked: &str,
        entries: &mut [RemoteEntry],
    ) -> Result<(), FsError> {
        let mut pending = entries
            .iter()
            .enumerate()
            .filter(|(_, listed)| {
                listed.kind == EntryKind::Other
                    && listed.mode.is_none()
                    && !listed.name.contains('/')
            })
            .map(|(index, _)| index)
            .collect::<Vec<_>>()
            .into_iter();
        let mut ahead: InFlight<(usize, String, Result<russh_sftp::protocol::Attrs, RawError>)> =
            InFlight::new();
        let mut error = None;
        loop {
            while error.is_none() && ahead.len() < LIST_AHEAD {
                let Some(index) = pending.next() else {
                    break;
                };
                let path = remote_join(checked, &entries[index].name);
                let raw = Arc::clone(&self.0.raw);
                ahead.push_back(tokio::spawn(async move {
                    let reply = raw.lstat(&path).await;
                    (index, path, reply)
                }));
            }
            let Some(next) = ahead.pop_front() else {
                break;
            };
            let (index, path, reply) = next
                .await
                .map_err(|_| self.observe_error(FsError::Disconnected(dir.to_owned())))?;
            if error.is_some() {
                continue;
            }
            match reply {
                Ok(stat) => {
                    let listed = &mut entries[index];
                    let mut metadata = entry(listed.name.clone(), &stat.attrs);
                    metadata.owner = metadata.owner.or(listed.owner.take());
                    metadata.group = metadata.group.or(listed.group.take());
                    *listed = metadata;
                }
                Err(raw) if has_status(&raw, StatusCode::PermissionDenied) => {
                    entries[index].kind = EntryKind::NoAccess;
                }
                Err(raw) if has_status(&raw, StatusCode::NoSuchFile) => {}
                Err(raw) => error = Some(self.raw_error(&path, raw)),
            }
        }
        error.map_or(Ok(()), Err)
    }

    async fn open_file(
        &self,
        path: &str,
        flags: OpenFlags,
        attrs: FileAttributes,
    ) -> Result<String, FsError> {
        self.0
            .raw
            .open(path, flags, attrs)
            .await
            .map(|h| h.handle)
            .map_err(|error| self.raw_error(path, error))
    }

    async fn close(&self, path: &str, handle: String) -> Result<(), FsError> {
        self.0
            .raw
            .close(handle)
            .await
            .map(drop)
            .map_err(|error| self.raw_error(path, error))
    }

    async fn read_chunk(
        &self,
        path: &str,
        handle: &str,
        offset: u64,
        len: u32,
    ) -> Result<Option<Vec<u8>>, FsError> {
        match self.0.raw.read(handle, offset, len).await {
            Ok(reply) if !reply.data.is_empty() && reply.data.len() <= len as usize => {
                Ok(Some(reply.data))
            }
            Ok(_) => Err(FsError::Io(format!("invalid SFTP read length for {path}"))),
            Err(error) if is_eof(&error) => Ok(None),
            Err(error) => Err(self.raw_error(path, error)),
        }
    }

    async fn read_chunks(
        &self,
        path: &str,
        handle: &str,
        offset: u64,
        len: u64,
    ) -> Result<Vec<u8>, FsError> {
        let mut bytes = Vec::new();
        while (bytes.len() as u64) < len {
            let received = bytes.len() as u64;
            let at = offset
                .checked_add(received)
                .ok_or_else(|| FsError::Io("SFTP read offset overflow".into()))?;
            let count = u32::try_from(len - received)
                .unwrap_or(u32::MAX)
                .min(self.0.read_len);
            let Some(chunk) = self.read_chunk(path, handle, at, count).await? else {
                break;
            };
            bytes.extend(chunk);
        }
        Ok(bytes)
    }

    async fn open_staged(&self, path: &str) -> Result<String, FsError> {
        self.create_file(
            path,
            FileAttributes {
                permissions: Some(PRIVATE_STAGE_MODE),
                ..FileAttributes::default()
            },
        )
        .await
    }

    async fn create_file(&self, path: &str, attrs: FileAttributes) -> Result<String, FsError> {
        match self
            .0
            .raw
            .open(
                path,
                OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                attrs,
            )
            .await
        {
            Ok(handle) => Ok(handle.handle),
            Err(error) => Err(self.create_error(path, error).await),
        }
    }

    async fn create_error(&self, path: &str, error: RawError) -> FsError {
        // Version 3 has no dedicated "already exists" status.
        if has_status(&error, StatusCode::Failure) {
            match self.0.raw.lstat(path).await {
                Ok(_) => return FsError::AlreadyExists(path.to_owned()),
                Err(probe) => {
                    let probe = self.raw_error(path, probe);
                    if matches!(probe, FsError::Disconnected(_)) {
                        return probe;
                    }
                }
            }
        }
        self.raw_error(path, error)
    }

    async fn ensure_absent(&self, path: &str) -> Result<(), FsError> {
        match self.0.raw.lstat(path).await {
            Ok(_) => Err(FsError::AlreadyExists(path.to_owned())),
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => Ok(()),
            Err(error) => Err(self.raw_error(path, error)),
        }
    }

    async fn write_chunks(&self, path: &str, handle: &str, data: &[u8]) -> Result<u64, FsError> {
        let chunk_len = self.0.write_len as usize;
        for (index, chunk) in data.chunks(chunk_len).enumerate() {
            self.0
                .raw
                .write(handle, (index * chunk_len) as u64, chunk.to_vec())
                .await
                .map_err(|error| self.raw_error(path, error))?;
        }
        Ok(data.len() as u64)
    }

    async fn copy_chunks(
        &self,
        from: &str,
        source: &str,
        to: &str,
        dest: &str,
    ) -> Result<u64, FsError> {
        let count = MAX_CHUNK.min(self.0.read_len).min(self.0.write_len);
        let mut offset = 0_u64;
        while let Some(chunk) = self.read_chunk(from, source, offset, count).await? {
            let next = offset
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| FsError::Io("SFTP copy offset overflow".into()))?;
            self.0
                .raw
                .write(dest, offset, chunk)
                .await
                .map_err(|error| self.raw_error(to, error))?;
            offset = next;
        }
        Ok(offset)
    }

    async fn staged_stat(&self, path: &str, handle: &str) -> Result<FsStat, FsError> {
        if self.0.fsync {
            self.0
                .raw
                .fsync(handle)
                .await
                .map_err(|error| self.raw_error(path, error))?;
        }
        self.file_stat(path, handle).await
    }

    async fn new_stage(
        &self,
        path: String,
        desired_mode: Option<u32>,
    ) -> Result<Box<SftpStage>, FsError> {
        let handle = self.open_staged(&path).await?;
        Ok(Box::new(SftpStage {
            fs: self.clone(),
            path,
            desired_mode: desired_mode.map(|mode| mode & 0o777),
            pending: StageCleanup {
                handle: Some(handle),
                stat: None,
                written_bytes: None,
                mode: PRIVATE_STAGE_MODE,
                alternate_mode: None,
            },
        }))
    }

    async fn replacement_source(&self, path: &str) -> Result<FileAttributes, FsError> {
        self.0
            .raw
            .lstat(path)
            .await
            .map(|reply| reply.attrs)
            .map_err(|error| self.raw_error(path, error))
    }

    fn ensure_replace_supported(&self, to: &str) -> Result<(), FsError> {
        if !self.0.posix_rename {
            return Err(cannot_replace(
                to,
                "server does not support posix-rename@openssh.com",
            ));
        }
        Ok(())
    }

    async fn replace(&self, from: &str, to: &str) -> Result<(), FsError> {
        self.ensure_replace_supported(to)?;
        let target = match self.0.raw.lstat(to).await {
            Ok(target) => target.attrs,
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => {
                return self
                    .0
                    .raw
                    .rename(from, to)
                    .await
                    .map(drop)
                    .map_err(|error| self.raw_error(to, error));
            }
            Err(error) => return Err(self.raw_error(to, error)),
        };
        if super::kind(&target) == EntryKind::Dir {
            return Err(FsError::NotAFile(to.to_owned()));
        }
        let source = self.replacement_source(from).await?;
        check_replacement_owner(&source, &target, to)?;
        self.0
            .posix_rename(from, to)
            .await
            .map_err(|error| self.raw_error(to, error))
    }
    async fn verify_stage(&self, path: &str, staged: &FsStat) -> Result<FileAttributes, FsError> {
        let changed = || FsError::CannotReplace {
            path: path.to_owned(),
            reason: "staged file changed before publication".into(),
        };
        let current = self.replacement_source(path).await.map_err(|_| changed())?;
        if staged.known_size.is_none()
            || staged.entry.mode.is_none()
            || fs_stat(path, &current) != *staged
        {
            return Err(changed());
        }
        Ok(current)
    }

    async fn set_stage_mode(&self, path: &str, mode: u32) -> Result<(), FsError> {
        self.0
            .raw
            .setstat(
                path,
                FileAttributes {
                    permissions: Some(mode),
                    ..FileAttributes::default()
                },
            )
            .await
            .map(drop)
            .map_err(|error| self.raw_error(path, error))
    }

    async fn write_cleanup_token(&self, handle: &str, offset: u64) -> Option<CleanupToken> {
        let expected_size = offset.checked_add(CLEANUP_TOKEN_LEN as u64)?;
        let mut bytes = [0_u8; CLEANUP_TOKEN_LEN];
        SysRng.try_fill_bytes(&mut bytes).ok()?;
        self.0
            .raw
            .write(handle, offset, bytes.to_vec())
            .await
            .ok()?;
        Some(CleanupToken {
            offset,
            expected_size,
            bytes,
        })
    }

    async fn matches_cleanup_token(
        &self,
        path: &str,
        token: &CleanupToken,
    ) -> Result<bool, FsError> {
        // The caller verified the pathname with LSTAT. This check also works
        // when the server refuses FSTAT on read handles.
        let handle = self
            .open_file(path, OpenFlags::READ, FileAttributes::default())
            .await?;
        let opened = Box::new(SftpRead {
            fs: self.clone(),
            path: path.to_owned(),
            handle: Some(handle),
        });
        let result = self
            .read_chunks(
                path,
                opened.handle()?,
                token.offset,
                (CLEANUP_TOKEN_LEN + 1) as u64,
            )
            .await;
        let closed = opened.close().await;
        result.and_then(|bytes| closed.map(|()| bytes == token.bytes))
    }

    async fn verify_stage_for_cleanup(
        &self,
        path: &str,
        pending: StageCleanup,
        current: &FsStat,
        cleanup_token: Option<&CleanupToken>,
    ) -> Result<(), FsError> {
        let unverified = || cannot_replace(path, "staged file could not be verified for cleanup");
        if current.entry.kind != EntryKind::File {
            return Err(unverified());
        }
        if let Some(mut stat) = pending.stat {
            if pending.alternate_mode.is_some() && current.entry.mode == pending.alternate_mode {
                stat.entry.mode = pending.alternate_mode;
            }
            return if stat.known_size.is_some() && stat.entry.mode.is_some() && stat == *current {
                Ok(())
            } else {
                Err(unverified())
            };
        }
        let token = cleanup_token.ok_or_else(unverified)?;
        if current.known_size != Some(token.expected_size)
            || current.entry.mode.map(|mode| mode & 0o777) != Some(pending.mode)
            || !self
                .matches_cleanup_token(path, token)
                .await
                .map_err(|_| unverified())?
            || fs_stat(
                path,
                &self
                    .replacement_source(path)
                    .await
                    .map_err(|_| unverified())?,
            ) != *current
        {
            return Err(unverified());
        }
        Ok(())
    }

    // A successful removal can still carry a failed permission rollback.
    async fn cleanup_stage(
        &self,
        path: &str,
        mut pending: StageCleanup,
    ) -> Result<Option<FsError>, FsError> {
        let mut cleanup_token = None;
        if let Some(handle) = pending.handle.take() {
            if pending.stat.is_none() {
                pending.stat = self.file_stat(path, &handle).await.ok();
            }
            if pending.stat.is_none()
                && let Some(written_bytes) = pending.written_bytes
            {
                // Mark the open file regardless of what now occupies its pathname.
                cleanup_token = self.write_cleanup_token(&handle, written_bytes).await;
            }
            let _ = self.close(path, handle).await;
        }
        let checked = self.checked_entry(path).await?;
        let current = match self.replacement_source(&checked).await {
            Ok(current) => fs_stat(&checked, &current),
            Err(FsError::NotFound(_)) => return Ok(None),
            Err(error) => return Err(error),
        };
        let needs_rollback = pending
            .alternate_mode
            .is_some_and(|mode| mode != PRIVATE_STAGE_MODE && current.entry.mode == Some(mode));
        self.verify_stage_for_cleanup(&checked, pending, &current, cleanup_token.as_ref())
            .await?;
        let rollback = if needs_rollback {
            let rollback = self
                .set_stage_mode(&checked, PRIVATE_STAGE_MODE)
                .await
                .err();
            let mut expected = current;
            if rollback.is_none() {
                expected.entry.mode = Some(PRIVATE_STAGE_MODE);
            }
            match self.replacement_source(&checked).await {
                Ok(attrs) if fs_stat(&checked, &attrs) == expected => {}
                Ok(_) => {
                    let reason = rollback.as_ref().map_or_else(
                        || "staged file metadata changed after permission rollback; permissions may remain widened".to_owned(),
                        |error| format!("staged file metadata changed; permissions may remain widened after rollback failed: {error}"),
                    );
                    return Err(cannot_replace(&checked, &reason));
                }
                Err(FsError::NotFound(_)) => return Ok(rollback),
                Err(error) => return Err(error),
            }
            rollback
        } else {
            None
        };
        match self.0.raw.remove(&checked).await {
            Ok(_) => Ok(rollback),
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => Ok(rollback),
            Err(error) => {
                let error = self.raw_error(&checked, error);
                if let Some(rollback) = rollback {
                    return Err(FsError::Io(format!(
                        "{checked}: remove failed: {error}; permissions may remain widened after rollback failed: {rollback}"
                    )));
                }
                Err(error)
            }
        }
    }
}

fn cannot_replace(path: &str, reason: &str) -> FsError {
    FsError::CannotReplace {
        path: path.to_owned(),
        reason: reason.into(),
    }
}

fn check_replacement_owner(
    source: &FileAttributes,
    target: &FileAttributes,
    path: &str,
) -> Result<(), FsError> {
    if source.uid.is_none()
        || source.uid != target.uid
        || source.gid.is_none()
        || source.gid != target.gid
    {
        return Err(cannot_replace(
            path,
            "owner or group differs or is unavailable",
        ));
    }
    Ok(())
}

struct CleanupToken {
    offset: u64,
    expected_size: u64,
    bytes: [u8; CLEANUP_TOKEN_LEN],
}

#[derive(Clone)]
struct StageCleanup {
    handle: Option<String>,
    stat: Option<FsStat>,
    written_bytes: Option<u64>,
    mode: u32,
    alternate_mode: Option<u32>,
}

struct SftpStage {
    fs: SftpProjectFs,
    path: String,
    desired_mode: Option<u32>,
    pending: StageCleanup,
}

impl SftpStage {
    fn handle(&self) -> &str {
        self.pending
            .handle
            .as_deref()
            .expect("unsealed stage owns the open handle")
    }

    async fn seal(&mut self, written: Result<(), FsError>) -> Result<(), FsError> {
        let result = async {
            written?;
            self.pending.stat = Some(self.fs.staged_stat(&self.path, self.handle()).await?);
            let closed = self.fs.close(&self.path, self.handle().to_owned()).await;
            self.pending.handle.take();
            closed
        }
        .await;
        match result {
            Ok(()) => Ok(()),
            Err(primary) => Err(self.cleanup_after_error(primary).await),
        }
    }

    async fn cleanup(&mut self) -> Result<Option<FsError>, FsError> {
        let result = self
            .fs
            .cleanup_stage(&self.path, self.pending.clone())
            .await;
        self.pending.handle.take();
        self.pending.stat.take();
        self.pending.written_bytes.take();
        self.pending.alternate_mode = None;
        result
    }

    async fn cleanup_after_error(&mut self, mut primary: FsError) -> FsError {
        let details = match self.cleanup().await {
            Ok(None) => return primary,
            Ok(Some(rollback)) => format!(
                "; permission rollback failed before removing the staged file at {}: {rollback}",
                self.path
            ),
            Err(cleanup) => format!("; staged file may remain at {}: {cleanup}", self.path),
        };
        match &mut primary {
            FsError::CannotReplace { reason, .. }
            | FsError::NotFound(reason)
            | FsError::PermissionDenied(reason)
            | FsError::AlreadyExists(reason)
            | FsError::NotADirectory(reason)
            | FsError::NotAFile(reason)
            | FsError::Disconnected(reason)
            | FsError::Io(reason) => reason.push_str(&details),
            _ => return FsError::Io(format!("{primary}{details}")),
        }
        primary
    }

    async fn check_publish_replace(
        &self,
        from: &str,
        to: &str,
        expected: PublishTarget,
    ) -> Result<(), FsError> {
        self.fs.ensure_replace_supported(to)?;
        let source = self.fs.verify_stage(from, self.stat()).await?;
        let target = self.fs.replacement_source(to).await?;
        let kind = super::kind(&target);
        if kind != expected.kind {
            return Err(cannot_replace(to, "target type changed before replacement"));
        }
        if kind == EntryKind::File {
            let mode = target.permissions.map(|mode| mode & 0o777);
            if mode.is_none() || mode != expected.mode || mode != self.desired_mode {
                return Err(cannot_replace(
                    to,
                    "target permissions changed before replacement",
                ));
            }
        }
        if kind == EntryKind::Dir {
            return Err(FsError::NotAFile(to.to_owned()));
        }
        check_replacement_owner(&source, &target, to)
    }

    fn publish(
        mut self: Box<Self>,
        to: &str,
        expected: Option<PublishTarget>,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        let to = to.to_owned();
        Box::pin(async move {
            let result = async {
                let from = self.fs.checked_entry(&self.path).await?;
                let to = self.fs.checked_entry(&to).await?;
                let replace = expected.is_some();
                if let Some(expected) = expected {
                    self.check_publish_replace(&from, &to, expected).await?;
                } else {
                    self.fs.ensure_absent(&to).await?;
                    self.fs.verify_stage(&from, self.stat()).await?;
                }
                if let Some(mode) = self.desired_mode
                    && self.stat().entry.mode != Some(mode)
                {
                    self.pending.alternate_mode = Some(mode);
                    self.fs.set_stage_mode(&from, mode).await?;
                }
                let renamed = if replace {
                    self.fs.0.posix_rename(&from, &to).await
                } else {
                    self.fs.0.raw.rename(&from, &to).await.map(drop)
                };
                if let Err(error) = renamed {
                    return Err(if replace {
                        self.fs.raw_error(&to, error)
                    } else {
                        self.fs.create_error(&to, error).await
                    });
                }
                Ok(())
            }
            .await;
            match result {
                Ok(()) => {
                    self.pending.stat.take();
                    Ok(())
                }
                Err(primary) => Err(self.cleanup_after_error(primary).await),
            }
        })
    }
}

impl Drop for SftpStage {
    fn drop(&mut self) {
        if (self.pending.handle.is_some() || self.pending.stat.is_some())
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            let (fs, path, pending) = (self.fs.clone(), self.path.clone(), self.pending.clone());
            runtime.spawn(async move {
                let _ = fs.cleanup_stage(&path, pending).await;
            });
        }
    }
}

impl ProjectStage for SftpStage {
    fn stat(&self) -> &FsStat {
        self.pending
            .stat
            .as_ref()
            .expect("sealed stage has metadata")
    }

    fn publish_replace(
        self: Box<Self>,
        to: &str,
        expected: PublishTarget,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        self.publish(to, Some(expected))
    }

    fn publish_no_replace(self: Box<Self>, to: &str) -> BoxFuture<'static, Result<(), FsError>> {
        self.publish(to, None)
    }

    fn discard(mut self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>> {
        Box::pin(async move { self.cleanup().await.map(drop) })
    }
}

struct SftpRead {
    fs: SftpProjectFs,
    path: String,
    handle: Option<String>,
}

impl SftpRead {
    fn handle(&self) -> Result<&str, FsError> {
        self.handle
            .as_deref()
            .ok_or_else(|| FsError::Io("SFTP handle is closed".into()))
    }

    fn begin_close(&mut self) -> Option<tokio::task::JoinHandle<Result<(), FsError>>> {
        let handle = self.handle.take()?;
        let fs = self.fs.clone();
        let path = self.path.clone();
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn(async move { fs.close(&path, handle).await }))
    }
}

impl Drop for SftpRead {
    fn drop(&mut self) {
        self.begin_close();
    }
}

impl ProjectReadHandle for SftpRead {
    fn stat(&self) -> BoxFuture<'_, Result<FsStat, FsError>> {
        Box::pin(async { self.fs.file_stat(&self.path, self.handle()?).await })
    }

    fn read_at(&self, offset: u64, len: u64) -> BoxFuture<'_, Result<Vec<u8>, FsError>> {
        Box::pin(async move {
            self.fs
                .read_chunks(&self.path, self.handle()?, offset, len)
                .await
        })
    }

    fn close(mut self: Box<Self>) -> BoxFuture<'static, Result<(), FsError>> {
        let closed = self.begin_close();
        Box::pin(async move {
            match closed {
                Some(task) => task.await.map_err(|error| FsError::Io(error.to_string()))?,
                None => Ok(()),
            }
        })
    }
}

fn parse_path(path: &str) -> Result<HostPath, FsError> {
    HostPath::parse(OsFamily::Posix, path).map_err(|error| FsError::Io(error.to_string()))
}

fn has_status(error: &RawError, code: StatusCode) -> bool {
    matches!(error, RawError::Status(status) if status.status_code == code)
}

fn map_raw_error(path: &str, error: RawError) -> FsError {
    if let RawError::Status(status) = &error {
        match status.status_code {
            StatusCode::NoSuchFile => return FsError::NotFound(path.to_owned()),
            StatusCode::PermissionDenied => return FsError::PermissionDenied(path.to_owned()),
            StatusCode::NoConnection | StatusCode::ConnectionLost => {
                return FsError::Disconnected(path.to_owned());
            }
            _ => {}
        }
    }
    mapped_error(path, server_error(error))
}

fn mapped_error(path: &str, error: SftpError) -> FsError {
    match error {
        SftpError::Closed => FsError::Disconnected(path.to_owned()),
        SftpError::TooMany(limit) => FsError::TooManyEntries(limit),
        error => FsError::Io(format!("{path}: {error}")),
    }
}

fn fs_stat(path: &str, attrs: &FileAttributes) -> FsStat {
    FsStat {
        entry: entry(base_name(path).to_owned(), attrs),
        known_size: attrs.size,
        hard_links: None,
    }
}

impl ProjectFs for SftpProjectFs {
    fn is_open(&self) -> bool {
        self.0.is_open()
    }

    fn closed(&self) -> BoxFuture<'static, ()> {
        self.0.closed()
    }

    fn bind_root(
        self: Arc<Self>,
        root: &str,
    ) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async move {
            let original = parse_path(root)?;
            let canonical = parse_path(&self.realpath(root).await?)?;
            Ok(Arc::new(Self(
                Arc::clone(&self.0),
                Some(Arc::new(RemoteRoot {
                    original,
                    canonical,
                })),
            )) as Arc<dyn ProjectFs>)
        })
    }

    fn family(&self) -> OsFamily {
        OsFamily::Posix
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        Box::pin(async move {
            if self.1.is_some() {
                self.checked_existing(path).await
            } else {
                self.realpath(path).await
            }
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            let checked = self.checked_existing(path).await?;
            let attrs = self
                .0
                .raw
                .stat(&checked)
                .await
                .map_err(|error| self.raw_error(path, error))?
                .attrs;
            Ok(fs_stat(path, &attrs))
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            let checked = self.checked_entry(path).await?;
            let attrs = self
                .0
                .raw
                .lstat(&checked)
                .await
                .map_err(|error| self.raw_error(path, error))?
                .attrs;
            Ok(fs_stat(path, &attrs))
        })
    }

    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        Box::pin(async move {
            let checked = self.checked_existing(dir).await?;
            let mut entries = self
                .0
                .list_dir(&checked)
                .await
                .map_err(|error| match error {
                    ListError::Raw(error) => self.raw_error(dir, error),
                    error => self.observe_error(mapped_error(dir, error.into())),
                })?;
            self.resolve_missing_kinds(dir, &checked, &mut entries)
                .await?;
            Ok(entries)
        })
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>> {
        Box::pin(async move {
            Ok(Box::new(self.open_regular(path, OpenFlags::READ).await?)
                as Box<dyn ProjectReadHandle>)
        })
    }

    fn probe_writable<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            Box::new(self.open_regular(path, OpenFlags::WRITE).await?)
                .close()
                .await
        })
    }

    fn write_staged<'a>(
        &'a self,
        path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        Box::pin(async move {
            let mut stage = self
                .new_stage(self.checked_entry(path).await?, mode)
                .await?;
            let written = self.write_chunks(&stage.path, stage.handle(), data).await;
            stage.pending.written_bytes = written.as_ref().ok().copied();
            stage.seal(written.map(drop)).await?;
            Ok(stage as Box<dyn ProjectStage>)
        })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        Box::pin(async move {
            let to = self.checked_entry(to).await?;
            let source = Box::new(self.open_regular(from, OpenFlags::READ).await?);
            let mut stage = self.new_stage(to, mode).await?;
            let copied = self
                .copy_chunks(&source.path, source.handle()?, &stage.path, stage.handle())
                .await;
            stage.pending.written_bytes = copied.as_ref().ok().copied();
            let source_closed = source.close().await;
            stage.seal(copied.and(source_closed)).await?;
            Ok(stage as Box<dyn ProjectStage>)
        })
    }

    fn rename_no_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            let from = &self.checked_entry(from).await?;
            let to = &self.checked_entry(to).await?;
            self.ensure_absent(to).await?;
            match self.0.raw.rename(from, to).await {
                Ok(_) => Ok(()),
                Err(error) => Err(self.create_error(to, error).await),
            }
        })
    }

    fn rename_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            let from = self.checked_entry(from).await?;
            let to = self.checked_entry(to).await?;
            self.replace(&from, &to).await
        })
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            let path = &self.checked_entry(path).await?;
            self.ensure_absent(path).await?;
            match self.0.raw.mkdir(path, FileAttributes::default()).await {
                Ok(_) => Ok(()),
                Err(error) => Err(self.create_error(path, error).await),
            }
        })
    }

    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            let path = &self.checked_entry(path).await?;
            self.ensure_absent(path).await?;
            let handle = self.create_file(path, FileAttributes::default()).await?;
            // The server already acknowledged creation with the exclusive open.
            let _ = self.close(path, handle).await;
            Ok(())
        })
    }
}

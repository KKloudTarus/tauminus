// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::Arc;

use russh_sftp::protocol::OpenFlags;
use tauminus_app::ports::{
    BoxFuture, EntryKind, FsError, FsStat, ProjectFs, ProjectReadHandle, RemoteEntry, SftpError,
};
use tauminus_domain::{HostPath, OsFamily, remote_join};

use super::{
    FileAttributes, InFlight, LIST_AHEAD, ListError, MAX_CHUNK, RawError, Sftp, StatusCode,
    base_name, entry, is_eof, server_error,
};

#[cfg(test)]
mod tests;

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

    async fn realpath(&self, path: &str) -> Result<String, FsError> {
        self.0
            .raw
            .realpath(path)
            .await
            .map_err(|error| fs_error(path, error))?
            .files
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
            .map_err(|error| fs_error(path, error))?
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
            .map_err(|error| fs_error(&path, error))?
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
                .map_err(|_| FsError::Disconnected(dir.to_owned()))?;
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
                Err(raw) => error = Some(fs_error(&path, raw)),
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
            .map_err(|error| fs_error(path, error))
    }

    async fn close(&self, path: &str, handle: String) -> Result<(), FsError> {
        self.0
            .raw
            .close(handle)
            .await
            .map(drop)
            .map_err(|error| fs_error(path, error))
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
            Err(error) => Err(fs_error(path, error)),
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
                permissions: Some(0o600),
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
        if has_status(&error, StatusCode::Failure) && self.0.raw.lstat(path).await.is_ok() {
            FsError::AlreadyExists(path.to_owned())
        } else {
            fs_error(path, error)
        }
    }

    async fn ensure_absent(&self, path: &str) -> Result<(), FsError> {
        match self.0.raw.lstat(path).await {
            Ok(_) => Err(FsError::AlreadyExists(path.to_owned())),
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => Ok(()),
            Err(error) => Err(fs_error(path, error)),
        }
    }

    async fn write_chunks(&self, path: &str, handle: &str, data: &[u8]) -> Result<(), FsError> {
        let chunk_len = self.0.write_len as usize;
        for (index, chunk) in data.chunks(chunk_len).enumerate() {
            self.0
                .raw
                .write(handle, (index * chunk_len) as u64, chunk.to_vec())
                .await
                .map_err(|error| fs_error(path, error))?;
        }
        Ok(())
    }

    async fn copy_chunks(
        &self,
        from: &str,
        source: &str,
        to: &str,
        dest: &str,
    ) -> Result<(), FsError> {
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
                .map_err(|error| fs_error(to, error))?;
            offset = next;
        }
        Ok(())
    }

    async fn staged_stat(
        &self,
        path: &str,
        handle: &str,
        mode: Option<u32>,
    ) -> Result<FsStat, FsError> {
        let raw = &self.0.raw;
        if self.0.fsync {
            raw.fsync(handle)
                .await
                .map_err(|error| fs_error(path, error))?;
        }
        if let Some(mode) = mode {
            let attrs = FileAttributes {
                permissions: Some(mode & 0o777),
                ..FileAttributes::default()
            };
            raw.fsetstat(handle, attrs)
                .await
                .map_err(|error| fs_error(path, error))?;
        }
        let attrs = raw
            .fstat(handle)
            .await
            .map_err(|error| fs_error(path, error))?
            .attrs;
        Ok(fs_stat(path, &attrs))
    }

    async fn finish_staged(
        &self,
        path: &str,
        handle: String,
        written: Result<(), FsError>,
        mode: Option<u32>,
    ) -> Result<FsStat, FsError> {
        let result = match written {
            Ok(()) => self.staged_stat(path, &handle, mode).await,
            Err(error) => Err(error),
        };
        let closed = self.close(path, handle).await;
        let result = result.and_then(|stat| closed.map(|()| stat));
        if result.is_err() {
            let _ = self.remove_staged(path).await;
        }
        result
    }

    async fn replace(&self, from: &str, to: &str) -> Result<(), FsError> {
        let cannot_replace = |reason: &str| FsError::CannotReplace {
            path: to.to_owned(),
            reason: reason.into(),
        };
        if !self.0.posix_rename {
            return Err(cannot_replace(
                "server does not support posix-rename@openssh.com",
            ));
        }
        match self.0.raw.lstat(to).await {
            Ok(target) => {
                if entry(base_name(to).to_owned(), &target.attrs).kind == EntryKind::Dir {
                    return Err(FsError::NotAFile(to.to_owned()));
                }
                let source = self
                    .0
                    .raw
                    .lstat(from)
                    .await
                    .map_err(|error| fs_error(from, error))?;
                let differs =
                    |a: Option<u32>, b: Option<u32>| a.zip(b).is_some_and(|(a, b)| a != b);
                if differs(source.attrs.uid, target.attrs.uid)
                    || differs(source.attrs.gid, target.attrs.gid)
                {
                    return Err(cannot_replace("owner or group differs from target"));
                }
                self.0
                    .posix_rename(from, to)
                    .await
                    .map_err(|error| fs_error(to, error))
            }
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => self
                .0
                .raw
                .rename(from, to)
                .await
                .map(|_| ())
                .map_err(|error| fs_error(to, error)),
            Err(error) => Err(fs_error(to, error)),
        }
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

fn fs_error(path: &str, error: RawError) -> FsError {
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
                .map_err(|error| fs_error(path, error))?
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
                .map_err(|error| fs_error(path, error))?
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
                    ListError::Raw(error) => fs_error(dir, error),
                    error => mapped_error(dir, error.into()),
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
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            let path = self.checked_entry(path).await?;
            let handle = self.open_staged(&path).await?;
            let written = self.write_chunks(&path, &handle, data).await;
            self.finish_staged(&path, handle, written, mode).await
        })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            let to = self.checked_entry(to).await?;
            let source = Box::new(self.open_regular(from, OpenFlags::READ).await?);
            let dest = self.open_staged(&to).await?;
            let copied = self
                .copy_chunks(&source.path, source.handle()?, &to, &dest)
                .await;
            let source_closed = source.close().await;
            self.finish_staged(&to, dest, copied.and(source_closed), mode)
                .await
        })
    }

    fn remove_staged<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            let path = &self.checked_entry(path).await?;
            match self.0.raw.remove(path).await {
                Ok(_) => Ok(()),
                Err(error) if has_status(&error, StatusCode::NoSuchFile) => Ok(()),
                Err(error) => Err(fs_error(path, error)),
            }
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

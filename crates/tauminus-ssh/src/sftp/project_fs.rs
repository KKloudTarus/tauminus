// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use russh_sftp::protocol::OpenFlags;
use tauminus_app::ports::{BoxFuture, FsError, FsStat, ProjectFs, RemoteEntry, SftpError};
use tauminus_domain::OsFamily;

use super::{
    FileAttributes, ListError, MAX_CHUNK, RawError, Sftp, StatusCode, base_name, entry, is_eof,
    server_error,
};

#[cfg(test)]
mod tests;

/// The filesystem operations used by the project tree and editor over SFTP.
#[derive(Debug)]
pub struct SftpProjectFs(Sftp);

impl SftpProjectFs {
    pub(crate) fn new(sftp: Sftp) -> Self {
        Self(sftp)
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
            }
            Err(error) if has_status(&error, StatusCode::NoSuchFile) => {}
            Err(error) => return Err(fs_error(to, error)),
        }
        self.0
            .posix_rename(from, to)
            .await
            .map_err(|error| fs_error(to, error))
    }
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
        hard_links: None,
    }
}

impl ProjectFs for SftpProjectFs {
    fn family(&self) -> OsFamily {
        OsFamily::Posix
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        Box::pin(async move {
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
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            let attrs = self
                .0
                .raw
                .stat(path)
                .await
                .map_err(|error| fs_error(path, error))?
                .attrs;
            Ok(fs_stat(path, &attrs))
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            let attrs = self
                .0
                .raw
                .lstat(path)
                .await
                .map_err(|error| fs_error(path, error))?
                .attrs;
            Ok(fs_stat(path, &attrs))
        })
    }

    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        Box::pin(async move {
            self.0.list_dir(dir).await.map_err(|error| match error {
                ListError::Raw(error) => fs_error(dir, error),
                error => mapped_error(dir, error.into()),
            })
        })
    }

    fn read_range<'a>(
        &'a self,
        path: &'a str,
        offset: u64,
        len: u64,
    ) -> BoxFuture<'a, Result<Vec<u8>, FsError>> {
        Box::pin(async move {
            let handle = self
                .open_file(path, OpenFlags::READ, FileAttributes::default())
                .await?;
            let result = self.read_chunks(path, &handle, offset, len).await;
            let closed = self.close(path, handle).await;
            result.and_then(|bytes| closed.map(|()| bytes))
        })
    }

    fn probe_writable<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            let handle = self
                .open_file(path, OpenFlags::WRITE, FileAttributes::default())
                .await?;
            self.close(path, handle).await
        })
    }

    fn write_staged<'a>(
        &'a self,
        path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            let handle = self.open_staged(path).await?;
            let written = self.write_chunks(path, &handle, data).await;
            self.finish_staged(path, handle, written, mode).await
        })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        Box::pin(async move {
            let source = self
                .open_file(from, OpenFlags::READ, FileAttributes::default())
                .await?;
            let dest = match self.open_staged(to).await {
                Ok(handle) => handle,
                Err(error) => {
                    let _ = self.close(from, source).await;
                    return Err(error);
                }
            };
            let copied = self.copy_chunks(from, &source, to, &dest).await;
            let source_closed = self.close(from, source).await;
            self.finish_staged(to, dest, copied.and(source_closed), mode)
                .await
        })
    }

    fn remove_staged<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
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
        Box::pin(self.replace(from, to))
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            self.ensure_absent(path).await?;
            match self.0.raw.mkdir(path, FileAttributes::default()).await {
                Ok(_) => Ok(()),
                Err(error) => Err(self.create_error(path, error).await),
            }
        })
    }

    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        Box::pin(async move {
            self.ensure_absent(path).await?;
            let handle = self.create_file(path, FileAttributes::default()).await?;
            self.close(path, handle).await
        })
    }
}

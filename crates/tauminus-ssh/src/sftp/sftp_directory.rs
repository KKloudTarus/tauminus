// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::{
    FileAttributes, RawError, RemoteCopyDirectory, Sftp, SftpError, SftpPort, StatusCode,
    server_error,
};
use russh_sftp::protocol::OpenFlags;
use tauminus_domain::remote_join;

fn parent(path: &str) -> Result<&str, SftpError> {
    let (dir, name) = path.rsplit_once('/').ok_or(SftpError::Changed)?;
    if name.is_empty() || matches!(name, "." | "..") || !path.starts_with('/') {
        return Err(SftpError::Changed);
    }
    Ok(if dir.is_empty() { "/" } else { dir })
}

fn attrs(mode: u32) -> FileAttributes {
    FileAttributes {
        permissions: Some(mode),
        ..FileAttributes::default()
    }
}

impl Sftp {
    // Each entry is protected by the directory already verified above it.
    async fn protected_sftp_base(&self, base: &str, uid: u32) -> Result<(), SftpError> {
        let mut path = String::new();
        for part in std::iter::once("").chain(base.split('/').filter(|p| !p.is_empty())) {
            if matches!(part, "." | "..") {
                return Err(SftpError::Changed);
            }
            path = remote_join(&path, part);
            if path.is_empty() {
                path.push('/');
            }
            let s = self.raw.lstat(&path).await.map_err(server_error)?.attrs;
            let mode = s.permissions.ok_or(SftpError::Changed)?;
            if !s.is_dir()
                || !s.uid.is_some_and(|owner| owner == 0 || owner == uid)
                || (mode & 0o022 != 0 && mode & 0o1000 == 0)
            {
                if !s.is_dir()
                    || !self
                        .raw
                        .statvfs(&path)
                        .await
                        .is_ok_and(|fs| fs.flags & 1 != 0)
                {
                    return Err(SftpError::Changed);
                }
            }
        }
        Ok(())
    }

    pub(super) async fn prepare_sftp_directory(
        &self,
        destination: &str,
        mode: u32,
        modified: Option<u64>,
    ) -> Result<RemoteCopyDirectory, SftpError> {
        match self.raw.lstat(destination).await {
            Ok(_) => return Err(SftpError::Exists(destination.into())),
            Err(RawError::Status(s)) if s.status_code == StatusCode::NoSuchFile => {}
            Err(e) => return Err(server_error(e)),
        }
        let home = self.canonicalize(".").await?;
        let owner = self
            .raw
            .lstat(&home)
            .await
            .map_err(server_error)?
            .attrs
            .uid
            .ok_or(SftpError::Changed)?;
        let parent = self.canonicalize(parent(destination)?).await?;
        let nonce = data_encoding::HEXLOWER.encode(&rand::random::<[u8; 20]>());
        let name = format!(".tauminus-copy-{nonce}");
        let mut last = SftpError::Server("No protected SFTP staging directory is available".into());
        for candidate in [&parent, &home] {
            if candidate != &parent
                && let (Ok(target), Ok(base)) = (
                    self.raw.statvfs(&parent).await,
                    self.raw.statvfs(candidate).await,
                )
                && base.fs_id != target.fs_id
            {
                continue;
            }
            if self.protected_sftp_base(candidate, owner).await.is_err() {
                continue;
            }
            let holder = remote_join(candidate, &name);
            if let Err(e) = self.raw.mkdir(&holder, attrs(0o700)).await {
                last = server_error(e);
                continue;
            }
            let seal = remote_join(&holder, &nonce);
            let handle = self
                .raw
                .open(
                    &seal,
                    OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::EXCLUDE,
                    attrs(0o600),
                )
                .await
                .map_err(server_error)?
                .handle;
            let created = self.raw.fstat(&handle).await;
            self.raw.close(&handle).await.map_err(server_error)?;
            let uid = created
                .map_err(server_error)?
                .attrs
                .uid
                .ok_or(SftpError::Changed)?;
            self.protected_sftp_base(candidate, uid).await?;
            let metadata = self.raw.lstat(&holder).await.map_err(server_error)?.attrs;
            if !metadata.is_dir()
                || metadata.uid != Some(uid)
                || metadata.permissions.map(|p| p & 0o777) != Some(0o700)
            {
                return Err(SftpError::Changed);
            }
            // A same-parent rename works even after removing owner-write permission.
            // Where another account can modify the final parent, keep the work in
            // the protected home and finalize through an open directory handle.
            let work_path = if *candidate == parent && mode & 0o022 == 0 {
                format!("{holder}.contents")
            } else {
                remote_join(&holder, "contents")
            };
            if let Err(error) = self.raw.mkdir(&work_path, attrs(0o700)).await {
                self.raw.remove(&seal).await.map_err(server_error)?;
                self.raw.rmdir(&holder).await.map_err(server_error)?;
                return Err(server_error(error));
            }
            return Ok(RemoteCopyDirectory {
                destination: destination.into(),
                work_path,
                mode,
                modified,
                identity: tauminus_app::ports::DirectoryIdentity::Sftp { uid, nonce },
            });
        }
        Err(last)
    }

    async fn sftp_holder<'a>(
        &self,
        dir: &'a RemoteCopyDirectory,
    ) -> Result<(&'a str, String), SftpError> {
        let tauminus_app::ports::DirectoryIdentity::Sftp { uid, nonce } = &dir.identity else {
            return Err(SftpError::Changed);
        };
        let holder = match dir.work_path.strip_suffix(".contents") {
            Some(sibling) => sibling,
            None => parent(&dir.work_path)?,
        };
        self.protected_sftp_base(holder, *uid).await?;
        let seal = remote_join(holder, nonce);
        let attrs = self.raw.lstat(&seal).await.map_err(server_error)?.attrs;
        if !attrs.is_regular() || attrs.uid != Some(*uid) {
            return Err(SftpError::Changed);
        }
        Ok((holder, seal))
    }

    pub(super) async fn publish_sftp_directory(
        &self,
        dir: &RemoteCopyDirectory,
    ) -> Result<(), SftpError> {
        let (holder, seal) = self.sftp_holder(dir).await?;
        let time =
            dir.modified.map(u32::try_from).transpose().map_err(|_| {
                SftpError::Server("Directory timestamp exceeds SFTP v3 range".into())
            })?;
        let metadata = FileAttributes {
            atime: time,
            mtime: time,
            ..attrs(dir.mode & 0o777)
        };
        if dir.work_path.ends_with(".contents") {
            self.raw
                .setstat(&dir.work_path, metadata)
                .await
                .map_err(server_error)?;
            self.raw
                .rename(&dir.work_path, &dir.destination)
                .await
                .map_err(server_error)?;
        } else {
            let handle = self
                .raw
                .open(&dir.work_path, OpenFlags::READ, FileAttributes::default())
                .await
                .map_err(server_error)?
                .handle;
            let result: Result<(), SftpError> = async {
                // Verify directory FSETSTAT before publishing. All metadata operations use the handle.
                self.raw
                    .fsetstat(&handle, attrs(0o700))
                    .await
                    .map_err(server_error)?;
                self.raw
                    .rename(&dir.work_path, &dir.destination)
                    .await
                    .map_err(server_error)?;
                self.raw
                    .fsetstat(&handle, metadata)
                    .await
                    .map_err(server_error)?;
                Ok(())
            }
            .await;
            let close = self.raw.close(&handle).await;
            result?;
            close.map_err(server_error)?;
        }
        if self.raw.remove(&seal).await.is_ok() {
            let _ = self.raw.rmdir(holder).await;
        }
        Ok(())
    }

    pub(super) async fn discard_sftp_directory(
        &self,
        dir: &RemoteCopyDirectory,
    ) -> Result<(), SftpError> {
        let (holder, seal) = self.sftp_holder(dir).await?;
        self.raw.rmdir(&dir.work_path).await.map_err(server_error)?;
        self.raw.remove(&seal).await.map_err(server_error)?;
        self.raw.rmdir(holder).await.map_err(server_error)?;
        Ok(())
    }
}

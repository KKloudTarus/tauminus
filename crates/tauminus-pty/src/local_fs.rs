// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local filesystem implementation of [`ProjectFs`] for This computer
//! (ADR 0041, ADR 0010).
//!
//! Runs blocking filesystem operations on Tokio's blocking pool, enforces
//! ADR 0010 listing caps (100 000 entries / 32 MiB of names), marks unreadable
//! entries as [`EntryKind::NoAccess`], and enforces the Unix hard-link and
//! owner/group checks for [`FsError::CannotReplace`].

use std::fs::{self, Metadata, OpenOptions};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use tauminus_app::ports::{BoxFuture, EntryKind, FsError, FsStat, ProjectFs, RemoteEntry};
use tauminus_domain::OsFamily;
use tauminus_domain::project_files::{LIST_MAX_ENTRIES, LIST_MAX_NAME_BYTES};

/// Chunk size for streaming copies into a staged file (ADR 0041).
const COPY_CHUNK: usize = 256 * 1024;
/// Longest single filename kept in a listing (ADR 0010).
const MAX_LIST_NAME: usize = 4096;

/// Local filesystem adapter for This computer.
#[derive(Debug, Default, Clone, Copy)]
pub struct LocalProjectFs;

impl LocalProjectFs {
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl ProjectFs for LocalProjectFs {
    fn family(&self) -> OsFamily {
        if cfg!(windows) {
            OsFamily::Windows
        } else {
            OsFamily::Posix
        }
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        let path = PathBuf::from(path);
        Box::pin(async move {
            run_blocking(move || {
                let canon = fs::canonicalize(&path).map_err(|e| map_io(e, &path))?;
                canon.to_str().map(str::to_owned).ok_or_else(|| {
                    FsError::Io(format!("{}: path is not valid UTF-8", path.display()))
                })
            })
            .await
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let path = PathBuf::from(path);
        Box::pin(async move {
            run_blocking(move || {
                let meta = fs::metadata(&path).map_err(|e| map_io(e, &path))?;
                Ok(meta_to_stat(&path, &meta))
            })
            .await
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let path = PathBuf::from(path);
        Box::pin(async move {
            run_blocking(move || {
                let meta = fs::symlink_metadata(&path).map_err(|e| map_io(e, &path))?;
                Ok(meta_to_stat(&path, &meta))
            })
            .await
        })
    }

    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        let dir = PathBuf::from(dir);
        Box::pin(async move { run_blocking(move || list_dir(&dir)).await })
    }

    fn read_range<'a>(
        &'a self,
        path: &'a str,
        offset: u64,
        len: u64,
    ) -> BoxFuture<'a, Result<Vec<u8>, FsError>> {
        let path = PathBuf::from(path);
        Box::pin(async move { run_blocking(move || read_file_range(&path, offset, len)).await })
    }

    fn probe_writable<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        Box::pin(async move {
            run_blocking(move || {
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .map(drop)
                    .map_err(|e| map_io(e, &path))
            })
            .await
        })
    }

    fn write_staged<'a>(
        &'a self,
        staged_path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let staged = PathBuf::from(staged_path);
        let data = data.to_vec();
        Box::pin(async move { run_blocking(move || write_staged_file(&staged, &data, mode)).await })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        staged_to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let from = PathBuf::from(from);
        let staged = PathBuf::from(staged_to);
        Box::pin(
            async move { run_blocking(move || copy_file_to_staged(&from, &staged, mode)).await },
        )
    }

    fn remove_staged<'a>(&'a self, staged_path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let staged = PathBuf::from(staged_path);
        Box::pin(async move {
            run_blocking(move || match fs::remove_file(&staged) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
                Err(e) => Err(map_io(e, &staged)),
            })
            .await
        })
    }

    fn rename_no_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        let from = PathBuf::from(from);
        let to = PathBuf::from(to);
        Box::pin(async move { run_blocking(move || rename_without_replace(&from, &to)).await })
    }

    fn rename_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        let from = PathBuf::from(from);
        let to = PathBuf::from(to);
        Box::pin(async move { run_blocking(move || rename_with_replace(&from, &to)).await })
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        Box::pin(async move {
            run_blocking(move || fs::create_dir(&path).map_err(|e| map_io(e, &path))).await
        })
    }

    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        Box::pin(async move {
            run_blocking(move || {
                OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&path)
                    .map(drop)
                    .map_err(|e| map_io(e, &path))
            })
            .await
        })
    }
}

async fn run_blocking<T, F>(work: F) -> Result<T, FsError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, FsError> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| FsError::Io(e.to_string()))?
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly as a `Result::map_err` callback"
)]
fn map_io(error: std::io::Error, path: &Path) -> FsError {
    let label = path.display().to_string();
    match error.kind() {
        ErrorKind::NotFound => FsError::NotFound(label),
        ErrorKind::PermissionDenied => FsError::PermissionDenied(label),
        ErrorKind::AlreadyExists => FsError::AlreadyExists(label),
        ErrorKind::NotADirectory => FsError::NotADirectory(label),
        ErrorKind::CrossesDevices => FsError::CrossDevice,
        _ => FsError::Io(format!("{label}: {error}")),
    }
}

fn list_dir(dir: &Path) -> Result<Vec<RemoteEntry>, FsError> {
    let read = fs::read_dir(dir).map_err(|e| map_io(e, dir))?;
    let mut entries = Vec::new();
    let mut name_bytes = 0usize;
    for item in read {
        let entry = match item {
            Ok(e) => e,
            Err(e) if e.kind() == ErrorKind::PermissionDenied => continue,
            Err(e) => return Err(map_io(e, dir)),
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.len() > MAX_LIST_NAME {
            continue;
        }
        name_bytes += name.len();
        if entries.len() == LIST_MAX_ENTRIES || name_bytes > LIST_MAX_NAME_BYTES {
            return Err(FsError::TooManyEntries(LIST_MAX_ENTRIES));
        }
        let path = entry.path();
        match fs::symlink_metadata(&path) {
            Ok(meta) => entries.push(meta_to_entry(name, &meta)),
            Err(e) if e.kind() == ErrorKind::PermissionDenied => {
                entries.push(RemoteEntry {
                    name,
                    kind: EntryKind::NoAccess,
                    size: 0,
                    modified: None,
                    mode: None,
                    uid: None,
                    gid: None,
                    owner: None,
                    group: None,
                });
            }
            Err(_) => {}
        }
    }
    Ok(entries)
}

fn read_file_range(path: &Path, offset: u64, len: u64) -> Result<Vec<u8>, FsError> {
    let mut file = fs::File::open(path).map_err(|e| map_io(e, path))?;
    if offset > 0 {
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| map_io(e, path))?;
    }
    let cap = usize::try_from(len).unwrap_or(usize::MAX);
    let mut buf = Vec::with_capacity(cap.min(COPY_CHUNK));
    file.take(len)
        .read_to_end(&mut buf)
        .map_err(|e| map_io(e, path))?;
    Ok(buf)
}

fn create_private_staged(staged: &Path) -> Result<fs::File, FsError> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    opts.open(staged).map_err(|e| map_io(e, staged))
}

#[cfg_attr(
    not(unix),
    expect(
        clippy::unnecessary_wraps,
        reason = "Unix applies POSIX permissions and can fail with I/O errors"
    )
)]
fn apply_mode(file: &fs::File, mode: Option<u32>, path: &Path) -> Result<(), FsError> {
    #[cfg(unix)]
    if let Some(bits) = mode {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(fs::Permissions::from_mode(bits & 0o777))
            .map_err(|e| map_io(e, path))?;
    }
    #[cfg(not(unix))]
    let _ = (file, mode, path);
    Ok(())
}

fn write_staged_file(staged: &Path, data: &[u8], mode: Option<u32>) -> Result<FsStat, FsError> {
    let mut file = create_private_staged(staged)?;
    let res = (|| -> Result<FsStat, FsError> {
        file.write_all(data).map_err(|e| map_io(e, staged))?;
        file.sync_all().map_err(|e| map_io(e, staged))?;
        apply_mode(&file, mode, staged)?;
        let meta = file.metadata().map_err(|e| map_io(e, staged))?;
        Ok(meta_to_stat(staged, &meta))
    })();
    if res.is_err() {
        let _ = fs::remove_file(staged);
    }
    res
}

fn copy_file_to_staged(from: &Path, staged: &Path, mode: Option<u32>) -> Result<FsStat, FsError> {
    let mut src = fs::File::open(from).map_err(|e| map_io(e, from))?;
    let mut dst = create_private_staged(staged)?;
    let res = (|| -> Result<FsStat, FsError> {
        let mut buf = vec![0u8; COPY_CHUNK];
        loop {
            let n = src.read(&mut buf).map_err(|e| map_io(e, from))?;
            if n == 0 {
                break;
            }
            dst.write_all(&buf[..n]).map_err(|e| map_io(e, staged))?;
        }
        dst.sync_all().map_err(|e| map_io(e, staged))?;
        apply_mode(&dst, mode, staged)?;
        let meta = dst.metadata().map_err(|e| map_io(e, staged))?;
        Ok(meta_to_stat(staged, &meta))
    })();
    if res.is_err() {
        let _ = fs::remove_file(staged);
    }
    res
}

fn rename_without_replace(from: &Path, to: &Path) -> Result<(), FsError> {
    // Hard link + unlink is atomic and never replaces an existing file on POSIX
    // and NTFS. Directories or filesystems without hard links fall back to an
    // existence check + rename.
    let from_meta = fs::symlink_metadata(from).map_err(|e| map_io(e, from))?;
    if !from_meta.is_dir() {
        match fs::hard_link(from, to) {
            Ok(()) => {
                fs::remove_file(from).map_err(|e| map_io(e, from))?;
                return Ok(());
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                return Err(FsError::AlreadyExists(to.display().to_string()));
            }
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                return Err(FsError::CrossDevice);
            }
            Err(e) if e.kind() == ErrorKind::Unsupported => {
                // Fall through to checked rename below.
            }
            Err(e) => return Err(map_io(e, to)),
        }
    }
    if fs::symlink_metadata(to).is_ok() {
        return Err(FsError::AlreadyExists(to.display().to_string()));
    }
    fs::rename(from, to).map_err(|e| map_io(e, to))
}

fn rename_with_replace(from: &Path, to: &Path) -> Result<(), FsError> {
    #[cfg(unix)]
    if let Ok(dst_meta) = fs::symlink_metadata(to) {
        use std::os::unix::fs::MetadataExt as _;
        if dst_meta.nlink() > 1 {
            return Err(FsError::CannotReplace {
                path: to.display().to_string(),
                reason: "target has multiple hard links".into(),
            });
        }
        let src_meta = fs::symlink_metadata(from).map_err(|e| map_io(e, from))?;
        if src_meta.uid() != dst_meta.uid() || src_meta.gid() != dst_meta.gid() {
            return Err(FsError::CannotReplace {
                path: to.display().to_string(),
                reason: "owner or group differs from target".into(),
            });
        }
    }
    fs::rename(from, to).map_err(|e| map_io(e, to))
}

fn meta_to_stat(path: &Path, meta: &Metadata) -> FsStat {
    let name = path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    FsStat {
        entry: meta_to_entry(name, meta),
        hard_links: hard_links_of(meta),
    }
}

fn meta_to_entry(name: String, meta: &Metadata) -> RemoteEntry {
    let kind = if meta.file_type().is_symlink() {
        EntryKind::Link
    } else if meta.is_dir() {
        EntryKind::Dir
    } else if meta.is_file() {
        EntryKind::File
    } else {
        EntryKind::Other
    };
    let modified = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs());
    RemoteEntry {
        name,
        kind,
        size: meta.len(),
        modified,
        mode: mode_of(meta),
        uid: uid_of(meta),
        gid: gid_of(meta),
        owner: None,
        group: None,
    }
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "Windows returns None")]
fn mode_of(meta: &Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt as _;
    Some(meta.permissions().mode() & 0o7777)
}

#[cfg(not(unix))]
fn mode_of(_meta: &Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "Windows returns None")]
fn uid_of(meta: &Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    Some(meta.uid())
}

#[cfg(not(unix))]
fn uid_of(_meta: &Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "Windows returns None")]
fn gid_of(meta: &Metadata) -> Option<u32> {
    use std::os::unix::fs::MetadataExt as _;
    Some(meta.gid())
}

#[cfg(not(unix))]
fn gid_of(_meta: &Metadata) -> Option<u32> {
    None
}

#[cfg(unix)]
#[expect(clippy::unnecessary_wraps, reason = "Windows returns None")]
fn hard_links_of(meta: &Metadata) -> Option<u64> {
    use std::os::unix::fs::MetadataExt as _;
    Some(meta.nlink())
}

#[cfg(not(unix))]
fn hard_links_of(_meta: &Metadata) -> Option<u64> {
    None
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    use tauminus_app::ports::ProjectFs as _;
    use tauminus_app::project_files::contract::run_project_fs_contract;
    use tauminus_domain::HostPath;

    use super::LocalProjectFs;

    fn temp_dir(label: &str) -> std::path::PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "tauminus-local-fs-{label}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[tokio::test]
    async fn passes_shared_project_fs_contract() {
        let root_dir = temp_dir("contract");
        let outside_dir = temp_dir("outside");
        let outside_file = outside_dir.join("secret.txt");
        std::fs::write(&outside_file, "secret").unwrap();

        // Try creating an escaping symlink; on Windows without Developer Mode
        // symlink creation returns ERROR_PRIVILEGE_NOT_HELD, so only test when allowed.
        let link_path = root_dir.join("escape-link");
        let link_created = {
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&outside_file, &link_path).is_ok()
            }
            #[cfg(windows)]
            {
                std::os::windows::fs::symlink_file(&outside_file, &link_path).is_ok()
            }
        };

        let fs = Arc::new(LocalProjectFs::new());
        let root_str = root_dir.to_string_lossy().into_owned();
        let root_host = HostPath::parse(fs.family(), &root_str).unwrap();

        run_project_fs_contract(fs, root_host, link_created.then_some("escape-link")).await;

        let _ = std::fs::remove_dir_all(&root_dir);
        let _ = std::fs::remove_dir_all(&outside_dir);
    }
}

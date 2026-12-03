// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Local filesystem implementation of [`ProjectFs`] for This computer
//! (ADR 0041, ADR 0010).
//!
//! Runs blocking filesystem operations on Tokio's blocking pool, enforces
//! ADR 0010 listing caps (100 000 entries / 32 MiB of names), marks unreadable
//! entries as [`EntryKind::NoAccess`], and enforces the Unix hard-link and
//! owner/group checks for [`FsError::CannotReplace`].

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::UNIX_EPOCH;

use tauminus_app::ports::{
    BoxFuture, EntryKind, FsError, FsStat, ProjectFs, ProjectReadHandle, RemoteEntry,
};
use tauminus_domain::OsFamily;
use tauminus_domain::project_files::{LIST_MAX_ENTRIES, LIST_MAX_NAME_BYTES};

/// Chunk size for streaming copies into a staged file (ADR 0041).
const COPY_CHUNK: usize = 256 * 1024;
/// Longest single filename kept in a listing (ADR 0010).
const MAX_LIST_NAME: usize = 4096;

#[cfg(unix)]
#[path = "local_fs/unix.rs"]
mod platform;
#[cfg(windows)]
#[path = "local_fs/windows.rs"]
mod platform;

use platform::{Located, Root};

#[derive(Clone, Copy)]
enum RenameMode {
    NoReplace,
    Replace,
    PublishReplace,
}

/// Local filesystem adapter for This computer.
#[derive(Debug, Default)]
pub struct LocalProjectFs {
    root: Option<Arc<Root>>,
}

impl LocalProjectFs {
    #[must_use]
    pub const fn new() -> Self {
        Self { root: None }
    }

    fn rooted<T: Send + 'static>(
        &self,
        work: impl FnOnce(&Root) -> Result<T, FsError> + Send + 'static,
    ) -> BoxFuture<'static, Result<T, FsError>> {
        let root = self.root.clone();
        Box::pin(async move {
            let root = root.ok_or_else(|| FsError::Io("local project root is not open".into()))?;
            run_blocking(move || work(&root)).await
        })
    }

    fn rename(
        &self,
        from: &str,
        to: &str,
        mode: RenameMode,
    ) -> BoxFuture<'static, Result<(), FsError>> {
        let (from, to) = (PathBuf::from(from), PathBuf::from(to));
        self.rooted(move |root| {
            let from = root.locate(&from)?;
            let to = root.locate(&to)?;
            if !matches!(mode, RenameMode::NoReplace) {
                let source = from.lstat()?;
                match to.lstat() {
                    Ok(target) => check_replacement(&source, &target, to.path())?,
                    // The destination disappeared after the app decided to replace it.
                    Err(FsError::NotFound(_)) => return from.rename(&to, RenameMode::NoReplace),
                    Err(error) => return Err(error),
                }
            }
            from.rename(&to, mode)
        })
    }
}

impl ProjectFs for LocalProjectFs {
    fn bind_root(
        self: Arc<Self>,
        root: &str,
    ) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>> {
        let root = PathBuf::from(root);
        Box::pin(async move {
            let root = run_blocking(move || Root::open(root)).await?;
            Ok(Arc::new(Self {
                root: Some(Arc::new(root)),
            }) as Arc<dyn ProjectFs>)
        })
    }

    fn family(&self) -> OsFamily {
        if cfg!(windows) {
            OsFamily::Windows
        } else {
            OsFamily::Posix
        }
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| {
            let resolved = root.canonicalize(&path)?;
            resolved
                .into_os_string()
                .into_string()
                .map_err(|_| FsError::Io(format!("{}: path is not valid UTF-8", path.display())))
        })
    }

    fn stat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| {
            let resolved = root.canonicalize(&path)?;
            root.locate(&resolved)?.lstat()
        })
    }

    fn lstat<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| root.locate(&path)?.lstat())
    }

    fn list<'a>(&'a self, dir: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        let dir = PathBuf::from(dir);
        self.rooted(move |root| root.locate(&dir)?.list())
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| {
            let file = root.locate(&path)?.open_regular(false)?;
            Ok(Box::new(LocalRead {
                file: Arc::new(Mutex::new(file)),
                path,
            }) as Box<dyn ProjectReadHandle>)
        })
    }

    fn probe_writable<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| root.locate(&path)?.open_regular(true).map(drop))
    }

    fn write_staged<'a>(
        &'a self,
        staged_path: &'a str,
        data: &'a [u8],
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let staged = PathBuf::from(staged_path);
        let data = data.to_vec();
        self.rooted(move |root| {
            let staged = root.locate(&staged)?;
            write_staged_file(&staged, mode, |file| {
                file.write_all(&data)
                    .map_err(|error| map_io(error, staged.path()))
            })
        })
    }

    fn copy_to_staged<'a>(
        &'a self,
        from: &'a str,
        staged_to: &'a str,
        mode: Option<u32>,
    ) -> BoxFuture<'a, Result<FsStat, FsError>> {
        let from = PathBuf::from(from);
        let staged = PathBuf::from(staged_to);
        self.rooted(move |root| {
            let mut source = root.locate(&from)?.open_regular(false)?;
            let staged = root.locate(&staged)?;
            write_staged_file(&staged, mode, |file| {
                let mut buf = vec![0; COPY_CHUNK];
                loop {
                    let count = source
                        .read(&mut buf)
                        .map_err(|error| map_io(error, &from))?;
                    if count == 0 {
                        return Ok(());
                    }
                    file.write_all(&buf[..count])
                        .map_err(|error| map_io(error, staged.path()))?;
                }
            })
        })
    }

    fn remove_staged<'a>(&'a self, staged_path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let staged = PathBuf::from(staged_path);
        self.rooted(
            move |root| match root.locate(&staged).and_then(|path| path.remove()) {
                Err(FsError::NotFound(_)) => Ok(()),
                result => result,
            },
        )
    }

    fn rename_no_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        self.rename(from, to, RenameMode::NoReplace)
    }

    fn rename_replace<'a>(
        &'a self,
        from: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        self.rename(from, to, RenameMode::Replace)
    }

    fn publish_replace<'a>(
        &'a self,
        staged_path: &'a str,
        to: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        self.rename(staged_path, to, RenameMode::PublishReplace)
    }

    fn mkdir<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| root.locate(&path)?.mkdir())
    }

    fn create_empty_file<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        let path = PathBuf::from(path);
        self.rooted(move |root| root.locate(&path)?.create(false).map(drop))
    }
}

struct LocalRead {
    file: Arc<Mutex<File>>,
    path: PathBuf,
}

impl ProjectReadHandle for LocalRead {
    fn stat(&self) -> BoxFuture<'_, Result<FsStat, FsError>> {
        let file = self.file.clone();
        let path = self.path.clone();
        Box::pin(async move {
            run_blocking(move || {
                let file = file
                    .lock()
                    .map_err(|error| FsError::Io(error.to_string()))?;
                let meta = file.metadata().map_err(|error| map_io(error, &path))?;
                Ok(meta_to_stat(&path, &meta))
            })
            .await
        })
    }

    fn read_at(&self, offset: u64, len: u64) -> BoxFuture<'_, Result<Vec<u8>, FsError>> {
        let file = self.file.clone();
        let path = self.path.clone();
        Box::pin(async move {
            run_blocking(move || {
                let mut file = file
                    .lock()
                    .map_err(|error| FsError::Io(error.to_string()))?;
                file.seek(SeekFrom::Start(offset))
                    .map_err(|error| map_io(error, &path))?;
                let mut bytes = Vec::new();
                (&mut *file)
                    .take(len)
                    .read_to_end(&mut bytes)
                    .map_err(|error| map_io(error, &path))?;
                Ok(bytes)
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

fn read_listing<N: AsRef<OsStr>>(
    items: impl IntoIterator<Item = Result<N, FsError>>,
    stat: impl Fn(&OsStr) -> Result<FsStat, FsError>,
) -> Result<Vec<RemoteEntry>, FsError> {
    let mut entries = Vec::new();
    let mut name_bytes = 0;
    let mut seen = 0;
    for item in items {
        let item = match item {
            Ok(item) => item,
            Err(FsError::PermissionDenied(_)) => continue,
            Err(error) => return Err(error),
        };
        let raw = item.as_ref();
        if raw == "." || raw == ".." {
            continue;
        }
        let name = raw.to_string_lossy();
        if name.len() > MAX_LIST_NAME {
            continue;
        }
        seen += 1;
        name_bytes += name.len();
        if seen > LIST_MAX_ENTRIES || name_bytes > LIST_MAX_NAME_BYTES {
            return Err(FsError::TooManyEntries(LIST_MAX_ENTRIES));
        }
        match stat(raw) {
            Ok(meta) => entries.push(meta.entry),
            Err(FsError::PermissionDenied(_)) => entries.push(RemoteEntry {
                name: name.into_owned(),
                kind: EntryKind::NoAccess,
                size: 0,
                modified: None,
                mode: None,
                uid: None,
                gid: None,
                owner: None,
                group: None,
            }),
            Err(_) => {}
        }
    }
    Ok(entries)
}

fn relative_path<'a>(
    path: &'a Path,
    original: &Path,
    canonical: &Path,
) -> Result<&'a Path, FsError> {
    let relative = path
        .strip_prefix(canonical)
        .or_else(|_| path.strip_prefix(original))
        .map_err(|_| FsError::EscapesRoot)?;
    if relative
        .components()
        .any(|part| !matches!(part, std::path::Component::Normal(_)))
    {
        return Err(FsError::EscapesRoot);
    }
    Ok(relative)
}

#[cfg_attr(
    not(unix),
    expect(
        clippy::unnecessary_wraps,
        reason = "Unix applies POSIX permissions and can fail with I/O errors"
    )
)]
fn apply_mode(file: &File, mode: Option<u32>, path: &Path) -> Result<(), FsError> {
    #[cfg(unix)]
    if let Some(bits) = mode {
        use std::os::unix::fs::PermissionsExt as _;
        file.set_permissions(std::fs::Permissions::from_mode(bits & 0o777))
            .map_err(|e| map_io(e, path))?;
    }
    #[cfg(not(unix))]
    let _ = (file, mode, path);
    Ok(())
}

fn write_staged_file(
    staged: &Located,
    mode: Option<u32>,
    write: impl FnOnce(&mut File) -> Result<(), FsError>,
) -> Result<FsStat, FsError> {
    let mut file = staged.create(true)?;
    let result = (|| {
        write(&mut file)?;
        apply_mode(&file, mode, staged.path())?;
        file.sync_all()
            .map_err(|error| map_io(error, staged.path()))?;
        let meta = file
            .metadata()
            .map_err(|error| map_io(error, staged.path()))?;
        Ok(meta_to_stat(staged.path(), &meta))
    })();
    if result.is_err() {
        drop(file);
        let _ = staged.remove();
    }
    result
}

fn check_replacement(source: &FsStat, target: &FsStat, to: &Path) -> Result<(), FsError> {
    let cannot_replace = |reason: &str| FsError::CannotReplace {
        path: to.display().to_string(),
        reason: reason.into(),
    };
    if source.entry.kind == EntryKind::Dir || target.entry.kind == EntryKind::Dir {
        return Err(cannot_replace(
            "atomic replacement requires non-directory entries",
        ));
    }
    if target.hard_links.is_some_and(|count| count > 1) {
        return Err(cannot_replace("target has multiple hard links"));
    }
    if source.entry.uid != target.entry.uid || source.entry.gid != target.entry.gid {
        return Err(cannot_replace("owner or group differs from target"));
    }
    Ok(())
}

fn meta_to_stat(path: &Path, meta: &Metadata) -> FsStat {
    let name = path.file_name().map_or_else(
        || path.to_string_lossy().into_owned(),
        |n| n.to_string_lossy().into_owned(),
    );
    FsStat {
        entry: meta_to_entry(name, meta),
        known_size: Some(meta.len()),
        hard_links: hard_links_of(meta),
    }
}

fn meta_to_entry(name: String, meta: &Metadata) -> RemoteEntry {
    let kind = if is_link(meta) {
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
fn is_link(meta: &Metadata) -> bool {
    meta.file_type().is_symlink()
}

#[cfg(windows)]
fn is_link(meta: &Metadata) -> bool {
    platform::is_reparse(meta)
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
    async fn rename_without_replacement_is_atomic_for_files_and_directories() {
        use tauminus_app::ports::FsError;

        let root = temp_dir("exclusive-rename");
        let fs = Arc::new(LocalProjectFs::new())
            .bind_root(root.to_str().unwrap())
            .await
            .unwrap();
        let source_file = root.join("source.txt");
        let dest_file = root.join("dest.txt");
        std::fs::write(&source_file, b"source").unwrap();
        std::fs::write(&dest_file, b"destination").unwrap();
        assert!(matches!(
            fs.rename_no_replace(source_file.to_str().unwrap(), dest_file.to_str().unwrap())
                .await,
            Err(FsError::AlreadyExists(_))
        ));
        assert_eq!(std::fs::read(&dest_file).unwrap(), b"destination");
        std::fs::remove_file(&dest_file).unwrap();
        fs.rename_no_replace(source_file.to_str().unwrap(), dest_file.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(std::fs::read(&dest_file).unwrap(), b"source");

        let source_dir = root.join("source-dir");
        let dest_dir = root.join("dest-dir");
        std::fs::create_dir(&source_dir).unwrap();
        std::fs::create_dir(&dest_dir).unwrap();
        std::fs::write(source_dir.join("marker"), b"source").unwrap();
        assert!(matches!(
            fs.rename_no_replace(source_dir.to_str().unwrap(), dest_dir.to_str().unwrap())
                .await,
            Err(FsError::AlreadyExists(_))
        ));
        assert_eq!(std::fs::read_dir(&dest_dir).unwrap().count(), 0);
        std::fs::remove_dir(&dest_dir).unwrap();
        fs.rename_no_replace(source_dir.to_str().unwrap(), dest_dir.to_str().unwrap())
            .await
            .unwrap();
        assert_eq!(std::fs::read(dest_dir.join("marker")).unwrap(), b"source");
        drop(fs);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn copy_over_symlink_publishes_with_source_mode() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        use tauminus_app::project_files::ProjectScope;
        use tauminus_app::project_files::contract::project_files_for_test;
        use tauminus_domain::HostRef;

        let root = temp_dir("copy-over-symlink");
        let source = root.join("source.txt");
        let target = root.join("target.txt");
        let referent = root.join("referent.txt");
        std::fs::write(&source, b"source contents").unwrap();
        std::fs::set_permissions(&source, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::write(&referent, b"referent contents").unwrap();
        symlink("referent.txt", &target).unwrap();

        let fs = Arc::new(LocalProjectFs::new());
        let scope = ProjectScope {
            host: HostRef::Local,
            root: HostPath::parse(fs.family(), root.to_str().unwrap()).unwrap(),
        };
        let project = project_files_for_test(fs);
        project
            .copy(&scope, "source.txt", "target.txt", true)
            .await
            .unwrap();

        let published = std::fs::symlink_metadata(&target).unwrap();
        assert!(published.is_file());
        assert_eq!(published.permissions().mode() & 0o777, 0o600);
        assert_eq!(std::fs::read(&target).unwrap(), b"source contents");
        assert_eq!(std::fs::read(&referent).unwrap(), b"referent contents");
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[tokio::test]
    async fn bound_root_preserves_the_selected_directory_identity() {
        let fixture = temp_dir("root-identity");
        let root = fixture.join("project");
        let moved = fixture.join("original");
        std::fs::create_dir(&root).unwrap();
        let fs = Arc::new(LocalProjectFs::new())
            .bind_root(root.to_str().unwrap())
            .await
            .unwrap();

        #[cfg(unix)]
        {
            std::fs::rename(&root, &moved).unwrap();
            std::fs::create_dir(&root).unwrap();
        }
        #[cfg(windows)]
        assert!(std::fs::rename(&root, &moved).is_err());

        fs.create_empty_file(root.join("created.txt").to_str().unwrap())
            .await
            .unwrap();
        #[cfg(unix)]
        {
            assert!(moved.join("created.txt").is_file());
            assert!(!root.join("created.txt").exists());
        }
        #[cfg(windows)]
        assert!(root.join("created.txt").is_file());

        drop(fs);
        std::fs::remove_dir_all(&fixture).unwrap();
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

    #[cfg(windows)]
    #[tokio::test]
    async fn passes_shared_project_fs_contract_through_a_windows_junction() {
        let fixture = temp_dir("junction-contract");
        let real_root = fixture.join("real");
        let junction = fixture.join("link");
        std::fs::create_dir(&real_root).unwrap();

        let status = std::process::Command::new("cmd")
            .args([
                "/C",
                "mklink",
                "/J",
                junction.to_str().unwrap(),
                real_root.to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed: {status}");

        let fs = Arc::new(LocalProjectFs::new());
        let root_str = junction.to_string_lossy().into_owned();
        let root_host = HostPath::parse(fs.family(), &root_str).unwrap();

        run_project_fs_contract(fs, root_host, None).await;

        let _ = std::fs::remove_dir(&junction);
        let _ = std::fs::remove_dir_all(&fixture);
    }
}

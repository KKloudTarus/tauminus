// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{
    ExecError, ExecRequest, GitReadSnapshot, PathPin, directory_pin, inspect_file,
    open_pinned_file, spawn_process,
};
use tauminus_app::ports::{
    GIT_COMPARISON_LIMIT, MAX_GIT_COMPARISON_BYTES, MAX_GIT_INDEX_SNAPSHOT_BYTES, sha256_hex,
};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

/// Owns the private Git directory through command exit and cancellation.
pub(super) struct GitSnapshotDir(PathBuf);

impl Drop for GitSnapshotDir {
    fn drop(&mut self) {
        #[cfg(windows)]
        make_private_files_writable(&self.0);
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl GitSnapshotDir {
    pub(super) fn prepare(
        policy: &GitReadSnapshot,
        argv: &mut [String],
    ) -> Result<Self, ExecError> {
        let temp = std::path::absolute(std::env::temp_dir()).map_err(setup_failed)?;
        Self::prepare_at(&temp, policy, argv)
    }

    pub(super) fn prepare_at(
        parent: &Path,
        policy: &GitReadSnapshot,
        argv: &mut [String],
    ) -> Result<Self, ExecError> {
        let index = policy.git_dir_argument(argv).ok_or_else(changed)?;
        let snapshot = Self::create_at(parent, "tm-git").map_err(setup_failed)?;
        let common = snapshot.0.join("common");
        fs::create_dir(&common).map_err(setup_failed)?;
        let git = if policy.git_dir == policy.common_dir {
            common.clone()
        } else {
            let worktree = snapshot.0.join("git");
            fs::create_dir(&worktree).map_err(setup_failed)?;
            write_readonly(&worktree.join("commondir"), b"../common\n")?;
            worktree
        };
        copy_policy(&policy.config, &common.join("config"), Some(b""))?;
        copy_policy(&policy.worktree_config, &git.join("config.worktree"), None)?;
        fs::create_dir(common.join("info")).map_err(setup_failed)?;
        copy_policy(
            &policy.info_attributes,
            &common.join("info/attributes"),
            Some(b"#\n"),
        )?;
        if let Some(pin) = &policy.excludes_file
            && let Some(index) = policy.excludes_file_argument(argv)
        {
            let excludes = common.join("global-exclude");
            copy_policy(pin, &excludes, Some(b""))?;
            argv[index] = format!(
                "core.excludesFile={}",
                excludes.to_str().ok_or_else(changed)?
            );
        }

        let source = Path::new(&policy.git_dir);
        let (head, _) = open_pinned_file(&source.join("HEAD")).map_err(|_| changed())?;
        let mut bytes = Vec::new();
        head.take(4097)
            .read_to_end(&mut bytes)
            .map_err(|_| changed())?;
        if bytes.len() > 4096 {
            return Err(changed());
        }
        write_readonly(&git.join("HEAD"), &bytes)?;
        link_directories(
            Path::new(&policy.common_dir),
            &common,
            &["objects", "refs", "modules"],
        )?;
        link_directories(source, &git, &["rebase-merge", "rebase-apply"])?;
        let mut remaining = MAX_GIT_INDEX_SNAPSHOT_BYTES;
        for (src, dst, files) in [
            (
                Path::new(&policy.common_dir),
                common.as_path(),
                &["packed-refs", "shallow", "info/exclude"][..],
            ),
            (
                source,
                git.as_path(),
                &[
                    "index",
                    "gitdir",
                    "MERGE_HEAD",
                    "CHERRY_PICK_HEAD",
                    "REVERT_HEAD",
                    "REBASE_HEAD",
                    "BISECT_LOG",
                ][..],
            ),
        ] {
            for name in files {
                remaining -= copy_metadata_file(
                    &src.join(name),
                    &dst.join(name),
                    remaining,
                    CopyMode::ReadOnly,
                )
                .map_err(setup_failed)?;
            }
        }
        for entry in fs::read_dir(source).map_err(setup_failed)? {
            let entry = entry.map_err(setup_failed)?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("sharedindex.") {
                remaining -= copy_metadata_file(
                    &entry.path(),
                    &git.join(name),
                    remaining,
                    CopyMode::ReadOnly,
                )
                .map_err(setup_failed)?;
            }
        }
        git.to_str()
            .ok_or_else(changed)?
            .clone_into(&mut argv[index]);
        Ok(snapshot)
    }

    pub(super) fn create_at(parent: &Path, prefix: &str) -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let pid = std::process::id();
        #[cfg(unix)]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        builder.mode(0o700);
        for _ in 0..128 {
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = parent.join(format!("{prefix}.{pid}.{sequence}"));
            #[cfg(unix)]
            let created = builder.create(&path);
            #[cfg(windows)]
            let created = crate::local_fs::create_private_directory(&path);
            match created {
                Ok(()) => return Ok(Self(path)),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => (),
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "Git snapshot names are occupied",
        ))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0
    }

    pub(super) async fn prepare_blob_comparison(
        &self,
        request: &mut ExecRequest,
        deadline: tokio::time::Instant,
        cancellation: impl Future<Output = ()>,
    ) -> Result<(), ExecError> {
        let policy = request.git_snapshot.as_ref().ok_or_else(changed)?;
        let comparison = policy.blob_comparison.as_ref().ok_or_else(changed)?;
        let argv = &mut request.argv;
        let start = policy.blob_arguments(argv).ok_or_else(changed)?;
        let before = self.0.join("before");
        let after = if let Some(source) = &comparison.worktree_file {
            let source = Path::new(source);
            let parent = source.parent().ok_or_else(changed)?;
            let root = argv
                .windows(2)
                .find(|pair| pair[0] == "--work-tree")
                .map(|pair| Path::new(&pair[1]))
                .ok_or_else(changed)?;
            let relative = parent.strip_prefix(root).map_err(|_| changed())?;
            if !relative
                .components()
                .all(|component| matches!(component, std::path::Component::Normal(_)))
            {
                return Err(changed());
            }
            let canonical_parent = fs::canonicalize(parent).map_err(|_| changed())?;
            if canonical_parent
                != fs::canonicalize(root)
                    .map_err(|_| changed())?
                    .join(relative)
            {
                return Err(changed());
            }
            let parent_id = directory_pin(parent)?;
            let after = self.0.join("after");
            copy_metadata_file(
                source,
                &after,
                MAX_GIT_COMPARISON_BYTES,
                CopyMode::Comparison {
                    file_mode: comparison.file_mode,
                },
            )
            .map_err(setup_failed)?;
            if !after.is_file() || directory_pin(parent)? != parent_id {
                return Err(changed());
            }
            after
        } else {
            PathBuf::from("/dev/null")
        };
        let git_dir = argv
            .windows(2)
            .find(|pair| pair[0] == "--git-dir")
            .map(|pair| &pair[1])
            .ok_or_else(changed)?;
        let object = &comparison.head_object;
        if !matches!(object.len(), 40 | 64) || !object.bytes().all(|byte| byte.is_ascii_hexdigit())
        {
            return Err(changed());
        }
        let blob_request = |action: &str| {
            let mut blob = ExecRequest::new(
                ["git", "--git-dir", git_dir, "cat-file", action, object]
                    .map(str::to_owned)
                    .to_vec(),
            );
            blob.env.clone_from(&request.env);
            blob.env_remove.clone_from(&request.env_remove);
            blob.pins.clone_from(&request.pins);
            blob
        };
        tokio::pin!(cancellation);
        let size = Box::pin(blob_size(
            blob_request("-s"),
            deadline,
            cancellation.as_mut(),
        ))
        .await?;
        extract_blob(
            &blob_request("blob"),
            &before,
            comparison.file_mode && comparison.head_executable,
            size,
            deadline,
            cancellation,
        )
        .await?;
        before
            .to_str()
            .ok_or_else(changed)?
            .clone_into(&mut argv[start]);
        after
            .to_str()
            .ok_or_else(changed)?
            .clone_into(&mut argv[start + 1]);
        Ok(())
    }
}

async fn blob_size(
    mut request: ExecRequest,
    deadline: tokio::time::Instant,
    cancellation: impl Future<Output = ()>,
) -> Result<u64, ExecError> {
    request.max_output = 64;
    let (mut child, _, stdout, stderr, group) = spawn_process(&request)?;
    let output = tokio::select! {
        biased;
        () = cancellation => Err(ExecError::Cancelled),
        result = tokio::time::timeout_at(deadline, super::collect(&mut child, stdout, stderr, &request, &group)) =>
            result.unwrap_or(Err(ExecError::TimedOut)),
    };
    let output = match output {
        Ok(output) => output,
        Err(error) => {
            group.cancel(&mut child).await;
            return Err(error);
        }
    };
    let size = std::str::from_utf8(&output.stdout)
        .ok()
        .and_then(|text| text.trim_end().parse::<u64>().ok())
        .filter(|_| output.code == Some(0) && !output.truncated)
        .ok_or_else(|| {
            ExecError::Spawn("could not determine the HEAD blob size for comparison".into())
        })?;
    if size > MAX_GIT_COMPARISON_BYTES {
        return Err(ExecError::Spawn(GIT_COMPARISON_LIMIT.into()));
    }
    Ok(size)
}

async fn extract_blob(
    request: &ExecRequest,
    before: &Path,
    executable: bool,
    size: u64,
    deadline: tokio::time::Instant,
    cancellation: impl Future<Output = ()>,
) -> Result<(), ExecError> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(before)
        .map_err(setup_failed)?;
    let mut writer = tokio::fs::File::from_std(file.try_clone().map_err(setup_failed)?);
    let (mut child, _, stdout, _, group) = spawn_process(request)?;
    let work = async {
        let bytes = tokio::io::copy(&mut stdout.take(MAX_GIT_COMPARISON_BYTES + 1), &mut writer)
            .await
            .map_err(setup_failed)?;
        if bytes > MAX_GIT_COMPARISON_BYTES {
            return Err(ExecError::Spawn(GIT_COMPARISON_LIMIT.into()));
        }
        writer.flush().await.map_err(setup_failed)?;
        if super::child_code(&mut child).await.map_err(setup_failed)? != Some(0) || bytes != size {
            return Err(ExecError::Spawn(
                "could not extract the HEAD blob for comparison".into(),
            ));
        }
        readonly(&file, executable).map_err(setup_failed)
    };
    let result = tokio::select! {
        biased;
        () = cancellation => Err(ExecError::Cancelled),
        result = tokio::time::timeout_at(deadline, work) => result.unwrap_or(Err(ExecError::TimedOut)),
    };
    if result.is_err() {
        group.cancel(&mut child).await;
        // Flush any Tokio file operation still in flight before deleting the snapshot.
        let _ = writer.flush().await;
    }
    result
}

fn changed() -> ExecError {
    ExecError::ScopeChanged("repository directory or Git policy changed during operation".into())
}

#[expect(
    clippy::needless_pass_by_value,
    reason = "used directly as a Result::map_err callback"
)]
fn setup_failed(error: io::Error) -> ExecError {
    ExecError::Spawn(format!("could not prepare private Git directory: {error}"))
}

fn write_readonly(path: &Path, bytes: &[u8]) -> Result<(), ExecError> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(setup_failed)?;
    file.write_all(bytes).map_err(setup_failed)?;
    readonly(&file, false).map_err(setup_failed)
}

fn readonly(file: &fs::File, executable: bool) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = if executable { 0o555 } else { 0o444 };
        file.set_permissions(fs::Permissions::from_mode(mode))
    }
    #[cfg(windows)]
    {
        let _ = executable;
        let mut permissions = file.metadata()?.permissions();
        permissions.set_readonly(true);
        file.set_permissions(permissions)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum CopyMode {
    ReadOnly,
    Writable,
    Comparison { file_mode: bool },
}

pub(super) fn copy_metadata_file(
    source: &Path,
    destination: &Path,
    cap: u64,
    mode: CopyMode,
) -> io::Result<u64> {
    let (file, id) = match open_pinned_file(source) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if metadata.len() > cap {
        return Err(io::Error::other(
            if matches!(mode, CopyMode::Comparison { .. }) {
                GIT_COMPARISON_LIMIT
            } else {
                "Git metadata exceeds the snapshot size limit"
            },
        ));
    }
    let mut copy = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    let bytes = io::copy(&mut (&file).take(cap + 1), &mut copy)?;
    if bytes > cap && matches!(mode, CopyMode::Comparison { .. }) {
        return Err(io::Error::other(GIT_COMPARISON_LIMIT));
    }
    let modified = metadata.modified()?;
    let current = file.metadata()?;
    if bytes != metadata.len()
        || bytes != current.len()
        || modified != current.modified()?
        || metadata.permissions() != current.permissions()
        || open_pinned_file(source)?.1 != id
    {
        return Err(io::Error::other("Git metadata changed during the snapshot"));
    }
    copy.set_modified(modified)?;
    if mode != CopyMode::Writable {
        #[cfg(unix)]
        let executable = {
            use std::os::unix::fs::PermissionsExt as _;
            matches!(mode, CopyMode::Comparison { file_mode: true })
                && metadata.permissions().mode() & 0o100 != 0
        };
        #[cfg(windows)]
        let executable = false;
        readonly(&copy, executable)?;
    }
    Ok(bytes)
}

fn copy_policy(pin: &PathPin, destination: &Path, default: Option<&[u8]>) -> Result<(), ExecError> {
    match pin {
        PathPin::FileSnapshot { path, id, sha256 } => {
            let file = inspect_file(path)?.ok_or_else(changed)?;
            if &file.id != id || sha256_hex(&file.bytes) != *sha256 {
                return Err(changed());
            }
            write_readonly(destination, &file.bytes)
        }
        PathPin::Absent { path } => {
            if !fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            {
                return Err(changed());
            }
            default.map_or(Ok(()), |bytes| write_readonly(destination, bytes))
        }
        PathPin::Dir { .. } => Err(changed()),
    }
}

fn link_directories(source: &Path, destination: &Path, names: &[&str]) -> Result<(), ExecError> {
    for name in names {
        let path = source.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => {
                if !fs::metadata(&path).map_err(setup_failed)?.is_dir() {
                    return Err(changed());
                }
                #[cfg(unix)]
                symlink(path, destination.join(name)).map_err(setup_failed)?;
                #[cfg(windows)]
                super::process_job::create_junction(&path, &destination.join(name))
                    .map_err(setup_failed)?;
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(setup_failed(error)),
        }
    }
    Ok(())
}

#[cfg(windows)]
#[expect(
    clippy::permissions_set_readonly_false,
    reason = "Windows only, where this clears the read-only attribute on private copies"
)]
fn make_private_files_writable(directory: &Path) {
    use std::os::windows::fs::MetadataExt as _;
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(metadata) = fs::symlink_metadata(&path) {
                if metadata.file_attributes() & 0x400 != 0 {
                    // Unlink junctions without traversing their live targets.
                    let _ = if metadata.file_attributes() & 0x10 != 0 {
                        fs::remove_dir(path)
                    } else {
                        fs::remove_file(path)
                    };
                    continue;
                }
                if metadata.is_dir() {
                    make_private_files_writable(&path);
                } else if metadata.permissions().readonly() {
                    let mut permissions = metadata.permissions();
                    permissions.set_readonly(false);
                    let _ = fs::set_permissions(path, permissions);
                }
            }
        }
    }
}

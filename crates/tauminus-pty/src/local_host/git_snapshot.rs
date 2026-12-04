// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, OpenOptions};
use std::io::{self, Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use super::{ExecError, GitReadSnapshot, PathPin, inspect_file, open_pinned_file};
use tauminus_app::ports::sha256_hex;

/// Owns the private Git directory through command exit and cancellation.
pub(super) struct GitSnapshotDir(PathBuf);

impl Drop for GitSnapshotDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl GitSnapshotDir {
    pub(super) fn prepare(
        policy: &GitReadSnapshot,
        argv: &mut [String],
    ) -> Result<Self, ExecError> {
        let index = policy.git_dir_argument(argv).ok_or_else(changed)?;
        let snapshot = Self::create().map_err(setup_failed)?;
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
        link_entries(
            Path::new(&policy.common_dir),
            &common,
            &[
                "objects",
                "refs",
                "packed-refs",
                "shallow",
                "modules",
                "info/exclude",
            ],
        )?;
        link_entries(
            source,
            &git,
            &[
                "index",
                "gitdir",
                "MERGE_HEAD",
                "CHERRY_PICK_HEAD",
                "REVERT_HEAD",
                "REBASE_HEAD",
                "BISECT_LOG",
                "rebase-merge",
                "rebase-apply",
            ],
        )?;
        for entry in fs::read_dir(source).map_err(setup_failed)? {
            let entry = entry.map_err(setup_failed)?;
            let name = entry.file_name();
            if name.to_string_lossy().starts_with("sharedindex.") {
                symlink(entry.path(), git.join(&name)).map_err(setup_failed)?;
            }
        }
        git.to_str()
            .ok_or_else(changed)?
            .clone_into(&mut argv[index]);
        Ok(snapshot)
    }

    fn create() -> io::Result<Self> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let temp = std::path::absolute(std::env::temp_dir())?;
        let pid = std::process::id();
        let mut builder = fs::DirBuilder::new();
        builder.mode(0o700);
        for _ in 0..128 {
            let sequence = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = temp.join(format!("tm-git.{pid}.{sequence}"));
            match builder.create(&path) {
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
        .mode(0o444)
        .open(path)
        .map_err(setup_failed)?;
    file.write_all(bytes).map_err(setup_failed)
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

fn link_entries(source: &Path, destination: &Path, names: &[&str]) -> Result<(), ExecError> {
    for name in names {
        let path = source.join(name);
        match fs::symlink_metadata(&path) {
            Ok(_) => symlink(path, destination.join(name)).map_err(setup_failed)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(setup_failed(error)),
        }
    }
    Ok(())
}

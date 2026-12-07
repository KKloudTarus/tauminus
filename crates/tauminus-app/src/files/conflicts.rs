// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use tauminus_domain::remote_parent;

/// What to do with the destination of a waiting file transfer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConflictChoice {
    Replace,
    Skip,
    KeepBoth,
}

/// The regular destination file whose replacement the user approved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FileVersion {
    pub size: u64,
    pub modified: Option<u64>,
    pub mode: Option<u32>,
}

impl FileVersion {
    /// The version of an already inspected local regular file.
    #[must_use]
    pub fn local(metadata: &std::fs::Metadata) -> Option<Self> {
        if !metadata.is_file() {
            return None;
        }
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::PermissionsExt as _;
            Some(metadata.permissions().mode() & 0o7777)
        };
        #[cfg(not(unix))]
        let mode = None;
        Some(Self {
            size: metadata.len(),
            modified: metadata.modified().ok().and_then(|time| {
                time.duration_since(std::time::UNIX_EPOCH)
                    .ok()
                    .map(|time| time.as_secs())
            }),
            mode,
        })
    }
}

/// Publishes a staged local file after checking the object actually moved
/// out of the destination. Both publish and restore reserve the name with
/// a hard link, so an entry created meanwhile is left alone.
///
/// # Errors
/// The approved file changed, or the filesystem refused the swap. If the
/// original could not be restored, the error names its recovery path.
pub fn publish_local_replacement(
    stage: (&Path, &std::fs::Metadata),
    destination: &Path,
    approval: FileVersion,
    baseline: &std::fs::Metadata,
) -> Result<(), SftpError> {
    publish_local_replacement_with(stage, destination, approval, baseline, || {})
}

fn publish_local_replacement_with(
    (stage, staged): (&Path, &std::fs::Metadata),
    destination: &Path,
    approval: FileVersion,
    baseline: &std::fs::Metadata,
    after_capture: impl FnOnce(),
) -> Result<(), SftpError> {
    use std::{fs, io::ErrorKind};

    let exists = || SftpError::Exists(destination.display().to_string());
    let lookup = |path| {
        fs::symlink_metadata(path).map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                exists()
            } else {
                error.into()
            }
        })
    };
    let approved = |metadata: &fs::Metadata| {
        FileVersion::local(metadata) == Some(approval) && same_local_file(metadata, baseline)
    };
    if !approved(&lookup(destination)?) {
        return Err(exists());
    }
    let parent = destination
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(".tauminus-replace-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        builder.permissions(fs::Permissions::from_mode(0o700));
    }
    let name = destination
        .file_name()
        .ok_or_else(|| std::io::Error::from(ErrorKind::InvalidInput))?;
    let workspace = builder.tempdir_in(parent)?;
    let backup = workspace.path().join("original");
    fs::create_dir(&backup)?;
    let workspace = workspace.keep();
    // Keep the original basename in the backup even if the process stops
    // before it can report where the file was moved.
    let original = backup.join(name);
    let replacement = workspace.join("replacement");
    let publish = || -> Result<(), SftpError> {
        // Verify hard-link support before moving the original and pin
        // the replacement independently of its staging name.
        fs::hard_link(stage, &replacement)?;
        let staged_link = lookup(&replacement)?;
        if !staged_link.is_file() || !same_local_file(&staged_link, staged) {
            return Err(SftpError::Changed);
        }
        fs::rename(destination, &original).map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                exists()
            } else {
                error.into()
            }
        })?;
        after_capture();
        let result = (|| {
            let moved = lookup(&original)?;
            if !approved(&moved) {
                return Err(exists());
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
                if staged_link.uid() != moved.uid() {
                    return Err(
                        std::io::Error::other("The staged file has a different owner").into(),
                    );
                }
                let mode = staged_link.mode() & moved.mode() & 0o777;
                let mode = if staged_link.gid() == moved.gid() {
                    mode
                } else {
                    mode & !0o070
                };
                fs::set_permissions(&replacement, fs::Permissions::from_mode(mode))?;
            }
            fs::hard_link(&replacement, destination).map_err(|error| {
                if error.kind() == ErrorKind::AlreadyExists {
                    exists()
                } else {
                    error.into()
                }
            })
        })();
        if let Err(error) = result {
            fs::hard_link(&original, destination).map_err(|restore| {
                SftpError::Local(std::io::Error::other(format!(
                    "{error}; could not restore the original ({restore}), kept at {}",
                    original.display()
                )))
            })?;
            let _ = fs::remove_file(&original);
            return Err(error);
        }
        let _ = fs::remove_file(&original);
        Ok(())
    };
    let result = publish();
    let _ = fs::remove_file(&replacement);
    let _ = fs::remove_dir(&backup);
    let _ = fs::remove_dir(&workspace);
    result
}

fn same_local_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if (a.dev(), a.ino(), a.uid(), a.gid()) != (b.dev(), b.ino(), b.uid(), b.gid()) {
            return false;
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt as _;
        if a.creation_time() != b.creation_time() {
            return false;
        }
    }
    a.len() == b.len()
        && a.modified().ok() == b.modified().ok()
        && a.permissions() == b.permissions()
}

pub(super) async fn local_version(path: &Path) -> Result<Option<FileVersion>, SftpError> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) => Ok(FileVersion::local(&metadata)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn destination_of(target: &Target) -> String {
    match &target.job {
        TransferJob::Download(job) => job.local.display().to_string(),
        TransferJob::Upload(job) => job.remote.clone(),
        TransferJob::Copy(job) => job.to.clone(),
    }
}

pub(super) async fn destination_version(
    target: &Target,
    session: Option<&dyn SftpPort>,
) -> Result<Option<FileVersion>, SftpError> {
    if let TransferJob::Download(job) = &target.job {
        return local_version(&job.local).await;
    }
    let session = session.ok_or(SftpError::Closed)?;
    let version = session.snapshot_metadata(&destination_of(target)).await?;
    Ok(version.and_then(|metadata| {
        (metadata.kind == crate::ports::EntryKind::File).then_some(FileVersion {
            size: metadata.len?,
            modified: metadata.mtime,
            mode: metadata.mode.map(|mode| mode & 0o7777),
        })
    }))
}

impl Files {
    /// Apply a choice to a file waiting at a name conflict.
    ///
    /// # Errors
    /// The row changed, its destination is busy, or its partial copy could
    /// not be cleaned up before changing the destination or skipping it.
    pub async fn resolve_conflict(
        &self,
        id: u64,
        revision: u64,
        choice: ConflictChoice,
        prompter: Arc<dyn Prompter>,
    ) -> Result<(), FilesError> {
        let (target, hint, key, name) = {
            let mut state = self.inner.lock();
            let snapshot = state.machine.snapshot(id).ok_or(FilesError::NoTransfer)?;
            if snapshot.status != TransferStatus::Conflict
                || snapshot.revision != revision
                || state.cleaning.contains(&id)
            {
                return Err(FilesError::Transition(TransferTransitionError::Illegal {
                    from: snapshot.status,
                    action: "resolve a changed or busy conflict",
                }));
            }
            let item = state.items.get(&id).ok_or(FilesError::NoTransfer)?;
            if item.retired {
                return Err(FilesError::NoSession);
            }
            let data = (
                item.target.clone(),
                item.last.clone(),
                item.key.clone(),
                original_copy_name(item).to_owned(),
            );
            state.cleaning.insert(id);
            state.conflict_preparing.insert(id);
            state.machine.touch(id);
            data
        };
        let mut preparation = ConflictPreparation {
            inner: &self.inner,
            id,
            active: true,
        };
        let result = self
            .prepare_conflict_choice(&target, &name, choice, hint.as_ref())
            .await;
        let result = {
            let mut state = self.inner.lock();
            if preparation.finish(&mut state) {
                Err(SftpError::Cancelled.into())
            } else {
                result.and_then(|next| {
                    apply_conflict_choice(&self.inner, &mut state, id, &key, choice, next, prompter)
                })
            }
        };
        pump(&self.inner);
        result
    }

    async fn prepare_conflict_choice(
        &self,
        target: &QueuedTarget,
        name: &str,
        choice: ConflictChoice,
        hint: Option<&Arc<dyn SftpPort>>,
    ) -> Result<Option<String>, FilesError> {
        let new_name = if choice == ConflictChoice::KeepBoth {
            Some(next_copy_name(&self.inner, target, name, hint).await?)
        } else {
            None
        };
        if choice != ConflictChoice::Replace
            && let Some(target) = target.remote()
        {
            match discard_target(&self.inner, target, hint).await {
                Discarded::Done => {}
                Discarded::Unreachable => return Err(SftpError::Closed.into()),
                Discarded::Failed(error) => return Err(SftpError::Server(error).into()),
            }
        }
        Ok(new_name)
    }
}

fn apply_conflict_choice(
    inner: &Arc<Inner>,
    state: &mut State,
    id: u64,
    old_key: &str,
    choice: ConflictChoice,
    name: Option<String>,
    prompter: Arc<dyn Prompter>,
) -> Result<(), FilesError> {
    if choice == ConflictChoice::Skip {
        state.machine.skip_conflict(id)?;
        release_key(state, old_key, id);
        if let Some(Item {
            target: QueuedTarget::Directory(handle),
            ..
        }) = state.items.get_mut(&id)
            && let Some(handle) = handle.take()
        {
            state.cleaning.insert(id);
            discard_directory(inner, id, handle);
        }
        return Ok(());
    }
    let item = state.items.get(&id).ok_or(FilesError::NoTransfer)?;
    if item.retired {
        return Err(FilesError::NoSession);
    }
    let mut target = item.target.clone();
    let overwrite = choice == ConflictChoice::Replace;
    let approval = if overwrite {
        Some(item.conflict_version.ok_or_else(|| {
            SftpError::Server(
                "The destination cannot be verified for replacement. Choose Keep both or Skip."
                    .into(),
            )
        })?)
    } else {
        None
    };
    let (destination, key) = match &mut target {
        QueuedTarget::Project(project) => {
            if let Some(name) = &name {
                project.destination.set_file_name(name);
            }
            project.overwrite = overwrite;
            project.approval = approval;
            let label = project.destination.display().to_string();
            (label.clone(), target_key(&label))
        }
        QueuedTarget::Remote(target) => {
            if let Some(origin) = &mut target.origin {
                origin.prompter = Arc::clone(&prompter);
            }
            target.prompter = prompter;
            target.approval = approval;
            match &mut target.job {
                TransferJob::Download(job) => {
                    if let Some(name) = &name {
                        job.local.set_file_name(name);
                    }
                    job.overwrite = overwrite;
                    let label = job.local.display().to_string();
                    (label.clone(), target_key(&label))
                }
                TransferJob::Upload(job) => {
                    if let Some(name) = &name {
                        job.remote = remote_join(remote_parent(&job.remote).unwrap_or("."), name);
                    }
                    job.overwrite = overwrite;
                    (job.remote.clone(), remote_key(&target.host, &job.remote))
                }
                TransferJob::Copy(job) => {
                    if let Some(name) = &name {
                        job.to = remote_join(remote_parent(&job.to).unwrap_or("."), name);
                    }
                    job.overwrite = overwrite;
                    (
                        format!("{}:{}", target.host, job.to),
                        remote_key(&target.host, &job.to),
                    )
                }
            }
        }
        QueuedTarget::Directory(Some(handle)) => {
            let name = name.as_ref().ok_or(FilesError::NoTransfer)?;
            let destination = if handle.destination_host().is_some() {
                remote_join(remote_parent(&item.destination).unwrap_or("."), name)
            } else {
                Path::new(&item.destination)
                    .with_file_name(name)
                    .display()
                    .to_string()
            };
            if let Some(next) = handle.with_prompter(prompter) {
                *handle = next;
            }
            let key = format!("directory/{}/{destination}", item.session);
            (destination, key)
        }
        QueuedTarget::Directory(None) => return Err(FilesError::NoTransfer),
    };
    if key != old_key && state.writing.contains_key(&key) {
        return Err(FilesError::Busy(key));
    }
    check_source(state, Some(id), &target, &key)?;
    state.machine.resolve_conflict(id)?;
    if let Some(target) = target.remote() {
        state.refused.retain(|r| !target.uses(&r.login));
    }
    release_key(state, old_key, id);
    state.writing.insert(key.clone(), id);
    state.take_seq += 1;
    supersede(state, &key, id);
    let item = state.items.get_mut(&id).ok_or(FilesError::NoTransfer)?;
    item.target = target;
    item.key = key;
    item.taken = state.take_seq;
    item.destination = destination;
    if let Some(name) = name {
        if matches!(item.target, QueuedTarget::Directory(_)) {
            item.directory_name = Some(name);
        } else {
            item.name = name;
        }
        item.ran = false;
        item.last = None;
        item.progress_tx.send_replace(TransferProgress::default());
    }
    item.resume = None;
    item.conflict_version = None;
    item.note = None;
    Ok(())
}

struct ConflictPreparation<'a> {
    inner: &'a Arc<Inner>,
    id: u64,
    active: bool,
}

impl ConflictPreparation<'_> {
    fn finish(&mut self, state: &mut State) -> bool {
        state.cleaning.remove(&self.id);
        state.machine.touch(self.id);
        self.active = false;
        state.conflict_preparing.remove(&self.id);
        let cancelled = state.machine.status(self.id) == Some(TransferStatus::Cancelled);
        if cancelled {
            if let Some(Item {
                target: QueuedTarget::Directory(handle),
                ..
            }) = state.items.get_mut(&self.id)
                && let Some(handle) = handle.take()
            {
                state.cleaning.insert(self.id);
                discard_directory(self.inner, self.id, handle);
            }
            if let Some((target, key, hint)) = take_for_discard(state, self.id) {
                let inner = Arc::clone(self.inner);
                let id = self.id;
                tokio::spawn(async move {
                    discard_and_report(&inner, id, &target, &key, hint.as_ref()).await;
                    pump(&inner);
                });
            }
        }
        cancelled
    }
}

impl Drop for ConflictPreparation<'_> {
    fn drop(&mut self) {
        if self.active {
            let inner = self.inner;
            self.finish(&mut inner.lock());
            pump(inner);
        }
    }
}

fn original_copy_name(item: &Item) -> &str {
    match &item.target {
        QueuedTarget::Project(project) => &project.path,
        QueuedTarget::Remote(target) => match &target.job {
            TransferJob::Download(job) => job.remote.rsplit('/').next().unwrap_or(&item.name),
            TransferJob::Upload(job) => job
                .local
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or(&item.name),
            TransferJob::Copy(job) => job.from.rsplit('/').next().unwrap_or(&item.name),
        },
        QueuedTarget::Directory(_) => &item.name,
    }
}

async fn next_copy_name(
    inner: &Arc<Inner>,
    target: &QueuedTarget,
    name: &str,
    hint: Option<&Arc<dyn SftpPort>>,
) -> Result<String, FilesError> {
    let mut remote = None;
    let (taken, validate, os): (HashSet<_>, ValidateName, _) = match target {
        QueuedTarget::Project(project) => (
            local_names(&project.destination).await?,
            tauminus_domain::native_transfer_name,
            LocalOs::current(),
        ),
        QueuedTarget::Remote(target) => match &target.job {
            TransferJob::Download(job) => (
                local_names(&job.local).await?,
                local_name,
                LocalOs::current(),
            ),
            job @ (TransferJob::Upload(_) | TransferJob::Copy(_)) => {
                let (path, validate): (&str, ValidateName) = match job {
                    TransferJob::Upload(job) => {
                        (&job.remote, tauminus_domain::native_transfer_name)
                    }
                    TransferJob::Copy(job) => (&job.to, local_name),
                    TransferJob::Download(_) => unreachable!(),
                };
                let parent = remote_parent(path).unwrap_or(".");
                let (taken, session) = remote_names(inner, target, parent, hint).await?;
                remote = Some((parent, session));
                (taken, validate, LocalOs::Unix)
            }
        },
        QueuedTarget::Directory(Some(handle)) => {
            let local = handle.destination_host().is_none();
            (
                handle.sibling_names().await?.into_iter().collect(),
                tauminus_domain::native_transfer_name,
                if local {
                    LocalOs::current()
                } else {
                    LocalOs::Unix
                },
            )
        }
        QueuedTarget::Directory(None) => return Err(FilesError::NoTransfer),
    };
    let lower = name.to_ascii_lowercase();
    let extension_at = if matches!(target, QueuedTarget::Directory(_)) {
        name.len()
    } else {
        [".tar.gz", ".tar.bz2", ".tar.xz", ".tar.zst"]
            .into_iter()
            .find(|extension| lower.ends_with(extension))
            .map(|extension| name.len() - extension.len())
            .or_else(|| name.rfind('.'))
            .filter(|&dot| dot != 0)
            .unwrap_or(name.len())
    };
    let (stem, extension) = name.split_at(extension_at);
    for count in 1..=100_001 {
        let candidate = format!("{stem} ({count}){extension}");
        if taken.contains(&candidate) {
            continue;
        }
        let candidate = checked_component(&candidate, validate, os)?;
        let occupied = if let Some((parent, sftp)) = &remote {
            sftp.snapshot_metadata(&remote_join(parent, &candidate))
                .await?
                .is_some()
        } else {
            match target {
                QueuedTarget::Project(project) => {
                    local_sibling_exists(&project.destination, &candidate).await?
                }
                QueuedTarget::Remote(target) => match &target.job {
                    TransferJob::Download(job) => {
                        local_sibling_exists(&job.local, &candidate).await?
                    }
                    _ => return Err(FilesError::NoTransfer),
                },
                QueuedTarget::Directory(Some(handle)) => handle.sibling_exists(&candidate).await?,
                _ => return Err(FilesError::NoTransfer),
            }
        };
        if !occupied {
            return Ok(candidate);
        }
    }
    Err(SftpError::Server("No available copy name".into()).into())
}

async fn local_sibling_exists(path: &Path, name: &str) -> Result<bool, SftpError> {
    match tokio::fs::symlink_metadata(path.with_file_name(name)).await {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

async fn local_names(path: &Path) -> Result<HashSet<String>, SftpError> {
    let parent = path
        .parent()
        .ok_or_else(|| SftpError::Server("Missing destination folder".into()))?;
    let mut entries = tokio::fs::read_dir(parent).await?;
    let mut names = HashSet::new();
    while let Some(entry) = entries.next_entry().await? {
        if names.len() >= 100_000 {
            return Err(SftpError::TooMany(100_000));
        }
        if let Ok(name) = entry.file_name().into_string() {
            names.insert(name);
        }
    }
    Ok(names)
}

async fn remote_names(
    inner: &Arc<Inner>,
    target: &Target,
    parent: &str,
    hint: Option<&Arc<dyn SftpPort>>,
) -> Result<(HashSet<String>, Arc<dyn SftpPort>), SftpError> {
    if let Some(sftp) = hint {
        match sftp.list(parent).await {
            Ok(entries) => {
                return Ok((
                    entries.into_iter().map(|entry| entry.name).collect(),
                    Arc::clone(sftp),
                ));
            }
            Err(SftpError::Closed) => {}
            Err(error) => return Err(error),
        }
    }
    let connection = inner
        .connections
        .live(&target.login)
        .ok_or(SftpError::Closed)?;
    let sftp = connection
        .open_sftp()
        .await
        .map_err(|error| SftpError::Server(error.to_string()))?;
    let names = sftp
        .list(parent)
        .await?
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    Ok((names, sftp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_late_entry_is_kept_and_the_original_can_be_recovered() {
        let folder = tempfile::tempdir().unwrap();
        let destination = folder.path().join("report.txt");
        let stage = folder.path().join("stage");
        fs::write(&destination, "original").unwrap();
        fs::write(&stage, "replacement").unwrap();
        let baseline = fs::symlink_metadata(&destination).unwrap();
        let staged = fs::symlink_metadata(&stage).unwrap();
        let approval = FileVersion::local(&baseline).unwrap();

        let error = publish_local_replacement_with(
            (&stage, &staged),
            &destination,
            approval,
            &baseline,
            || fs::write(&destination, "another copy").unwrap(),
        )
        .unwrap_err();

        assert_eq!(fs::read(&destination).unwrap(), b"another copy");
        let backup = fs::read_dir(folder.path())
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|entry| entry.is_dir())
            .unwrap()
            .join("original")
            .join("report.txt");
        assert_eq!(fs::read(&backup).unwrap(), b"original");
        assert!(error.to_string().contains(&backup.display().to_string()));
    }

    #[test]
    fn replacement_accepts_only_the_approved_destination_and_written_stage() {
        let folder = tempfile::tempdir().unwrap();
        let destination = folder.path().join("report.txt");
        let stage = folder.path().join("stage");
        fs::write(&destination, "original").unwrap();
        fs::write(&stage, "replacement").unwrap();
        let baseline = fs::symlink_metadata(&destination).unwrap();
        let staged = fs::symlink_metadata(&stage).unwrap();
        let approval = FileVersion::local(&baseline).unwrap();
        fs::write(&stage, "different stage").unwrap();
        assert!(matches!(
            publish_local_replacement((&stage, &staged), &destination, approval, &baseline),
            Err(SftpError::Changed),
        ));
        assert_eq!(fs::read(&destination).unwrap(), b"original");
        let staged = fs::symlink_metadata(&stage).unwrap();
        fs::write(&destination, "changed original").unwrap();
        assert!(matches!(
            publish_local_replacement((&stage, &staged), &destination, approval, &baseline),
            Err(SftpError::Exists(_)),
        ));
        let baseline = fs::symlink_metadata(&destination).unwrap();
        let approval = FileVersion::local(&baseline).unwrap();
        publish_local_replacement((&stage, &staged), &destination, approval, &baseline).unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"different stage");
        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 2);
    }
}

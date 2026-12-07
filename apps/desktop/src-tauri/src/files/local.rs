// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::path::{Path, PathBuf};
use std::sync::Arc;

use tauminus_app::{Files, ProjectFiles, ProjectScope};
use tauminus_domain::{HostPath, HostRef, OsFamily};
use tauri::State;
use tauri_plugin_dialog::DialogExt;

use super::{ChangeSpec, checked, invalid};
use crate::ipc::{CommandError, ErrorCode};

/// Local changes initiated in a file pane. Removing a directory requires it to be empty.
#[tauri::command]
#[specta::specta]
pub(crate) async fn local_change(
    files: State<'_, Arc<Files>>,
    change: ChangeSpec,
) -> Result<Option<u32>, CommandError> {
    if let ChangeSpec::SealDirectory { id, children } = change {
        files.seal_directory(u64::from(id), children.into_iter().map(u64::from).collect())?;
        return Ok(None);
    }
    match apply_change(change).await? {
        Some((path, name, handle)) => super::directory_row(&files, 0, &path, &name, handle),
        None => Ok(None),
    }
}

type PreparedDirectory = (String, String, Arc<dyn tauminus_app::ports::CopyDirectory>);
pub(super) async fn apply_change(
    change: ChangeSpec,
) -> Result<Option<PreparedDirectory>, CommandError> {
    if let ChangeSpec::Rename { from, to } = &change {
        use tauminus_app::ports::ProjectFs as _;
        let parent = Path::new(checked(from)?)
            .parent()
            .and_then(Path::to_str)
            .ok_or_else(|| invalid("Missing source folder"))?;
        let fs = Arc::new(tauminus_pty::LocalProjectFs::new())
            .bind_root(parent)
            .await
            .map_err(invalid)?;
        return fs
            .rename_no_replace(from, checked(to)?)
            .await
            .map(|()| None)
            .map_err(invalid);
    }
    tauri::async_runtime::spawn_blocking(move || {
        let result = match change {
            ChangeSpec::TransferMkdir {
                parent,
                name,
                local_source,
                mode,
                modified,
            } => {
                if local_source {
                    if Path::new(checked(&name)?).file_name() != Some(name.as_ref()) {
                        return Err(invalid("Expected a single native file name"));
                    }
                } else {
                    tauminus_domain::local_name(&name, tauminus_domain::LocalOs::current())
                        .map_err(invalid)?;
                }
                let path = Path::new(checked(&parent)?).join(&name);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
                    std::fs::DirBuilder::new()
                        .mode(0o700)
                        .create(&path)
                        .map_err(invalid)?;
                    if mode.is_some_and(|mode| mode & 0o777 != 0o700) || modified.is_some() {
                        let file = std::fs::OpenOptions::new()
                            .read(true)
                            .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_DIRECTORY)
                            .open(&path)
                            .map_err(invalid)?;
                        return Ok(Some((
                            path.to_string_lossy().into_owned(),
                            name,
                            Arc::new(LocalDirectory {
                                file,
                                mode,
                                modified,
                            })
                                as Arc<dyn tauminus_app::ports::CopyDirectory>,
                        )));
                    }
                    Ok(())
                }
                #[cfg(windows)]
                {
                    use std::os::windows::fs::OpenOptionsExt as _;
                    let _ = mode;
                    std::fs::create_dir(&path).map_err(invalid)?;
                    if modified.is_some() {
                        // Open the directory itself for FILE_WRITE_ATTRIBUTES. Reparse
                        // points are opened as entries rather than followed.
                        let file = std::fs::OpenOptions::new()
                            .access_mode(0x0100)
                            .custom_flags(0x0200_0000 | 0x0020_0000)
                            .open(&path)
                            .map_err(invalid)?;
                        return Ok(Some((
                            path.to_string_lossy().into_owned(),
                            name,
                            Arc::new(LocalDirectory { file, modified })
                                as Arc<dyn tauminus_app::ports::CopyDirectory>,
                        )));
                    }
                    Ok(())
                }
            }
            ChangeSpec::SealDirectory { .. } => unreachable!("handled by transfer queue"),
            ChangeSpec::Mkdir { path } => std::fs::create_dir(checked(&path)?),
            ChangeSpec::RemoveFile { path } => std::fs::remove_file(checked(&path)?),
            ChangeSpec::RemoveDir { path } => std::fs::remove_dir(checked(&path)?),
            ChangeSpec::Rename { .. } => unreachable!("rename handled above"),
            ChangeSpec::Chmod { path, mode } => {
                if mode > 0o7777 {
                    return Err(invalid("Invalid permissions"));
                }
                #[cfg(unix)]
                {
                    use nix::sys::stat::{FchmodatFlags, Mode, fchmodat};
                    fchmodat(
                        None,
                        Path::new(checked(&path)?),
                        Mode::from_bits_truncate(mode.try_into().map_err(invalid)?),
                        FchmodatFlags::NoFollowSymlink,
                    )
                    .map_err(std::io::Error::from)
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    return Err(invalid("Unix permissions are unavailable on this computer"));
                }
            }
        };
        result.map(|()| None).map_err(invalid)
    })
    .await
    .map_err(invalid)?
}

struct LocalDirectory {
    file: std::fs::File,
    #[cfg(unix)]
    mode: Option<u32>,
    modified: Option<u32>,
}

impl tauminus_app::ports::CopyDirectory for LocalDirectory {
    fn finish(
        &self,
    ) -> tauminus_app::ports::BoxFuture<'_, Result<(), tauminus_app::ports::SftpError>> {
        Box::pin(async {
            let failed =
                |error: std::io::Error| tauminus_app::ports::SftpError::Server(error.to_string());
            if let Some(seconds) = self.modified {
                self.file
                    .set_modified(
                        std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds.into()),
                    )
                    .map_err(failed)?;
            }
            #[cfg(unix)]
            if let Some(mode) = self.mode {
                use std::os::unix::fs::PermissionsExt as _;
                self.file
                    .set_permissions(std::fs::Permissions::from_mode(mode & 0o777))
                    .map_err(failed)?;
            }
            Ok(())
        })
    }
}

/// Opens the native multi-file or folder picker for a local transfer source.
#[tauri::command]
#[specta::specta]
pub(crate) async fn transfer_pick<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    folder: bool,
) -> Result<Vec<String>, CommandError> {
    tauri::async_runtime::spawn_blocking(move || {
        let dialog = app.dialog().file();
        let paths = if folder {
            dialog.blocking_pick_folder().map(|path| vec![path])
        } else {
            dialog.blocking_pick_files()
        };
        paths
            .unwrap_or_default()
            .into_iter()
            .map(|p| {
                p.into_path()
                    .map_err(invalid)?
                    .into_os_string()
                    .into_string()
                    .map_err(|_| invalid("The selected path cannot be represented as text"))
            })
            .collect()
    })
    .await
    .map_err(invalid)?
}

/// Queues a local file through the same anchored reader used for project downloads.
#[tauri::command]
#[specta::specta]
pub(crate) fn transfer_local(
    files: State<'_, Arc<Files>>,
    project_files: State<'_, Arc<ProjectFiles>>,
    path: String,
    into: String,
) -> Result<u32, CommandError> {
    let path = Path::new(checked(&path)?);
    let parent = path
        .parent()
        .ok_or_else(|| invalid("Missing source folder"))?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or_else(|| invalid("Missing file name"))?;
    let root = HostPath::parse(
        if cfg!(windows) {
            OsFamily::Windows
        } else {
            OsFamily::Posix
        },
        parent.to_str().ok_or_else(|| invalid("Invalid path"))?,
    )
    .map_err(invalid)?;
    let id = files.download_project(
        Arc::clone(&project_files),
        ProjectScope {
            host: HostRef::Local,
            root,
        },
        name,
        &PathBuf::from(checked(&into)?),
    )?;
    u32::try_from(id).map_err(|_| CommandError::new(ErrorCode::Internal, "Too many transfers"))
}

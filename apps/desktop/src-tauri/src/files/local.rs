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
pub(crate) async fn local_change(change: ChangeSpec) -> Result<(), CommandError> {
    tauri::async_runtime::spawn_blocking(move || {
        let result = match change {
            ChangeSpec::Mkdir { path } => std::fs::create_dir(checked(&path)?),
            ChangeSpec::RemoveFile { path } => std::fs::remove_file(checked(&path)?),
            ChangeSpec::RemoveDir { path } => std::fs::remove_dir(checked(&path)?),
            ChangeSpec::Rename { from, to } => std::fs::rename(checked(&from)?, checked(&to)?),
            ChangeSpec::Chmod { path, mode } => {
                if mode > 0o7777 {
                    return Err(invalid("Invalid permissions"));
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt as _;
                    let file = std::fs::File::open(checked(&path)?).map_err(invalid)?;
                    file.set_permissions(std::fs::Permissions::from_mode(mode))
                }
                #[cfg(not(unix))]
                {
                    let _ = path;
                    return Err(invalid("Unix permissions are unavailable on this computer"));
                }
            }
        };
        result.map_err(invalid)
    })
    .await
    .map_err(invalid)?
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
                    .map(|p| p.to_string_lossy().into_owned())
                    .map_err(invalid)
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

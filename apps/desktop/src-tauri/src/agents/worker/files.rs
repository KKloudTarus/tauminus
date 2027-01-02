// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Code and configuration belong to one local terminal, never its project.

use std::collections::HashSet;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use tauminus_app::ports::LaunchParts;
use tauminus_domain::{LocalOs, SessionId, local_name};
#[cfg(windows)]
use tauminus_guard::windows_image::PinnedFolder;
use tauminus_store::state::create_new_private;

pub(super) struct Runtime {
    folder: PathBuf,
    #[cfg(windows)]
    _pin: PinnedFolder,
}

impl Runtime {
    pub(super) fn open(home: &Path, data: &Path) -> io::Result<Self> {
        if !home.is_absolute() || !data.is_absolute() {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        #[cfg(unix)]
        let folder = tauminus_pty::endpoint::launch_folder(home, data)?;
        #[cfg(windows)]
        let folder = crate::held::real_folder(data)
            .ok_or(io::ErrorKind::PermissionDenied)?
            .join("worker-launch");
        Ok(Self {
            #[cfg(windows)]
            _pin: PinnedFolder::private(&folder)?,
            folder,
        })
    }

    /// Run before handing the arguments to the launcher. Keep the result
    /// until session end. A failed launch drops it immediately.
    pub(super) fn stage(
        &self,
        id: SessionId,
        parts: &mut LaunchParts,
    ) -> Result<Option<LaunchFiles>, &'static str> {
        if parts.files.is_empty() {
            return Ok(None);
        }
        let folder = self.folder.join(id.hex());
        let create = |path: &Path| {
            #[cfg(unix)]
            use std::os::unix::fs::DirBuilderExt as _;
            #[cfg(unix)]
            let made = fs::DirBuilder::new().mode(0o700).create(path);
            #[cfg(windows)]
            let made = fs::create_dir(path);
            made.map_err(|_| "Cannot create private launch folder")
        };
        create(&folder)?;
        let files = LaunchFiles(folder);
        let mut created = HashSet::new();
        for (name, bytes) in &parts.files {
            let mut path = files.0.clone();
            let mut components = name.split('/').peekable();
            while let Some(part) = components.next() {
                path.push(
                    local_name(part, LocalOs::Windows).map_err(|_| "Invalid launch file name")?,
                );
                // Only share directories created by this very launch.
                if components.peek().is_some() && created.insert(path.clone()) {
                    create(&path)?;
                }
            }
            create_new_private(&path)
                .and_then(|mut file| file.write_all(bytes))
                .map_err(|_| "Cannot write private launch file")?;
        }
        if let Some(index) = parts.args.iter().position(|arg| arg == "--settings") {
            let name = parts
                .args
                .get_mut(index + 1)
                .ok_or("Missing launch settings")?;
            if !parts.files.iter().any(|(file, _)| file == name) {
                return Err("Unknown launch settings");
            }
            *name = files
                .0
                .join(&*name)
                .into_os_string()
                .into_string()
                .map_err(|_| "Invalid launch path")?;
        }
        Ok(Some(files))
    }
}

pub(super) struct LaunchFiles(PathBuf);

impl Drop for LaunchFiles {
    fn drop(&mut self) {
        if fs::remove_dir_all(&self.0).is_err() {
            tracing::warn!("Could not remove private launch files");
        }
    }
}

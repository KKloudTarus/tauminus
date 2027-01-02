// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Code and configuration belong to one local terminal, never its project.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use tauminus_app::ports::{KeptSession, KeptShells, KeptState, LaunchParts, StreamFollower};
use tauminus_domain::{LocalOs, SessionId, local_name};
#[cfg(windows)]
use tauminus_guard::windows_image::PinnedFolder;
use tauminus_pty::held::try_session_lock;
use tauminus_store::state::create_new_private;

const LOCK: &str = ".active";

// A restore must not mistake the snapshot's temporary lock for a live owner.
pub(super) static PROBE: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn available(folder: &Path) -> bool {
    let _probe = PROBE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    try_session_lock(&folder.join(LOCK)).is_some()
}

#[cfg(windows)]
const LAUNCH_FOLDER: &str = "worker-launch";

/// Only the instance that bound the endpoint looks for old launches.
/// Snapshot before asking the holders. Both operations can block.
pub(crate) fn sweep_launch_files(
    home: &Path,
    data: &Path,
    calls: &mut tauminus_app::CallSetup,
    holders: Arc<dyn KeptShells>,
) {
    let Some(endpoint) = calls.endpoint.as_deref() else {
        return;
    };
    let home = home.to_owned();
    let data = data.to_owned();
    #[cfg(unix)]
    let folder = Path::new(endpoint).with_extension("launch");
    #[cfg(windows)]
    let _ = endpoint;
    #[cfg(windows)]
    let folder = data.join(LAUNCH_FOLDER);
    let root = folder.clone();
    let profile = (home.clone(), data.clone());
    calls.rejoin = Some(Arc::new(move |id, follower| {
        if !root.join(id.hex()).is_dir() {
            return follower;
        }
        let Some(mut files) = Runtime::open(&profile.0, &profile.1)
            .ok()
            .and_then(|runtime| runtime.rejoin(id))
        else {
            return follower;
        };
        files.follower = follower;
        Some(files.follow())
    }));
    tauri::async_runtime::spawn_blocking(move || {
        if folder.is_dir()
            && let Ok(runtime) = Runtime::open(&home, &data)
            && let Ok(snapshot) = runtime.snapshot()
            && !snapshot.0.is_empty()
        {
            snapshot.sweep(holders.listing());
        }
    });
}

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
            .join(LAUNCH_FOLDER);
        Ok(Self {
            #[cfg(windows)]
            _pin: PinnedFolder::private(&folder)?,
            folder,
        })
    }

    pub(super) fn snapshot(&self) -> io::Result<Snapshot> {
        let mut sessions = HashMap::new();
        for entry in fs::read_dir(&self.folder)? {
            let entry = entry?;
            if let Some(id) = entry.file_name().to_str().and_then(SessionId::parse)
                && entry.file_type()?.is_dir()
                && available(&entry.path())
            {
                sessions.insert(id, entry.path());
            }
        }
        Ok(Snapshot(sessions))
    }

    pub(super) fn rejoin(&self, id: SessionId) -> Option<LaunchFiles> {
        let folder = self.folder.join(id.hex());
        if !fs::symlink_metadata(&folder).ok()?.is_dir() {
            return None;
        }
        #[cfg(windows)]
        let _pin = PinnedFolder::pin(&folder).ok()?;
        let _probe = PROBE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let lock = try_session_lock(&folder.join(LOCK))?;
        Some(LaunchFiles {
            folder,
            detached: AtomicBool::new(true),
            lock: Some(lock),
            follower: None,
        })
    }

    /// Run before handing the arguments to the launcher. Keep the result
    /// until session end. Only a definite failure removes it immediately.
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
        let mut files = LaunchFiles {
            folder,
            detached: AtomicBool::new(false),
            lock: None,
            follower: None,
        };
        let lock = create_new_private(&files.folder.join(LOCK))
            .map_err(|_| "Cannot create private launch lock")?;
        lock.try_lock()
            .map_err(|_| "Cannot lock private launch files")?;
        files.lock = Some(lock);
        let mut created = HashSet::new();
        for (name, bytes) in &parts.files {
            let mut path = files.folder.clone();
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
                .folder
                .join(&*name)
                .into_os_string()
                .into_string()
                .map_err(|_| "Invalid launch path")?;
        }
        Ok(Some(files))
    }
}

pub(super) struct Snapshot(HashMap<SessionId, PathBuf>);

impl Snapshot {
    pub(super) fn sweep(mut self, listing: Result<(Vec<KeptSession>, bool), String>) {
        let Ok((sessions, true)) = listing else {
            return;
        };
        for session in sessions {
            if !matches!(
                session.state,
                KeptState::Ended { .. } | KeptState::Lost { restarted: true }
            ) {
                self.0.remove(&session.id);
            }
        }
        for path in self.0.values() {
            // A reattachment may have claimed it during discovery.
            if let Some(_lock) = try_session_lock(&path.join(LOCK)) {
                remove(path);
            }
        }
    }
}

pub(super) struct LaunchFiles {
    folder: PathBuf,
    detached: AtomicBool,
    lock: Option<fs::File>,
    follower: Option<Arc<dyn StreamFollower>>,
}

impl LaunchFiles {
    /// A holder may still be using the files after the app goes away.
    pub(super) fn detach(&self) {
        self.detached.store(true, Ordering::Relaxed);
    }

    pub(super) fn follow(self) -> Arc<dyn StreamFollower> {
        self.detach();
        Arc::new(self)
    }
}

impl Drop for LaunchFiles {
    fn drop(&mut self) {
        if !*self.detached.get_mut() {
            remove(&self.folder);
        }
    }
}

fn remove(path: &Path) {
    if fs::remove_dir_all(path).is_err() {
        tracing::warn!("Could not remove private launch files");
    }
}

impl StreamFollower for LaunchFiles {
    fn failed(&self, cause: tauminus_domain::agent_status::ExitCause) {
        if let Some(follower) = &self.follower {
            follower.failed(cause);
        }
    }

    fn ended(&self, end: tauminus_app::SessionEnd) {
        if !end.lost && (end.code.is_some() || end.signal.is_some()) {
            self.detached.store(false, Ordering::Relaxed);
        }
        if let Some(follower) = &self.follower {
            follower.ended(end);
        }
    }
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What makes `tauminus` work in a local terminal (#1187): the helper every
//! terminal is told of and the endpoint its commands reach.
//!
//! The helper is copied to `bin/<digest16>/tauminus[.exe]` in the app's data,
//! one folder for each build, and checked before use. On Windows the copy
//! stays pinned, so that nothing changes or moves it while the app runs.

use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
#[cfg(windows)]
use std::sync::{Mutex, PoisonError};

use tauminus_app::CallSetup;
use tauminus_app::ports::BoxFuture;
use tauminus_domain::SessionId;
use tauminus_domain::agent_call_wire::{Call, CallError, ErrorCode, Reply};
#[cfg(windows)]
use tauminus_guard::windows_image::PinnedImage;
use tauminus_pty::endpoint::{CallHandler, Endpoint};
use tauri::Manager as _;
use tracing::error;

/// The file name of the command and of each build's copy of the helper.
pub(crate) const NAME: &str = if cfg!(windows) {
    "tauminus.exe"
} else {
    "tauminus"
};

/// Gives the checked copy of this build's helper, or `None` without one. Blocks.
pub(crate) type Helper = Arc<dyn Fn() -> Option<PathBuf> + Send + Sync>;

/// The helper's name and digest as this build pinned them.
const NATIVE_HELPER: Option<(&str, &str)> = include!(concat!(env!("OUT_DIR"), "/native-helper.rs"));

fn helper(resources: Option<PathBuf>, data: &Path) -> Helper {
    let bundled = resources
        .zip(NATIVE_HELPER)
        .map(|(resources, (name, digest))| {
            (resources.join(crate::guard::BUNDLE_DIR).join(name), digest)
        });
    let bin = data.join("bin");
    #[cfg(unix)]
    {
        Arc::new(move || {
            let (path, digest) = bundled.as_ref()?;
            tauminus_pty::installed_command(path, digest, &bin)
        })
    }
    #[cfg(windows)]
    {
        let pinned = Mutex::new(None);
        Arc::new(move || {
            let (source, digest) = bundled.as_ref()?;
            let mut pinned = pinned.lock().unwrap_or_else(PoisonError::into_inner);
            if pinned.is_none() {
                match verified_copy(source, digest, &bin) {
                    Ok(image) => *pinned = Some(image),
                    Err(error) => tracing::warn!(%error, "the tauminus helper cannot be used"),
                }
            }
            pinned.as_ref().map(|image| image.path().to_path_buf())
        })
    }
}

/// The copy of `source` in the folder of its `digest`, checked and pinned.
#[cfg(windows)]
fn verified_copy(source: &Path, digest: &str, bin: &Path) -> io::Result<PinnedImage> {
    const LIMIT: u64 = 32 << 20;
    let folder = digest.get(..16).ok_or(io::ErrorKind::InvalidInput)?;
    let bin = crate::held::real_folder(bin).ok_or(io::ErrorKind::PermissionDenied)?;
    let copy = bin.join(folder).join(NAME);
    if let Ok(image) = PinnedImage::verify(&copy, digest, LIMIT) {
        return Ok(image);
    }
    replace(source, &copy)?;
    PinnedImage::verify(&copy, digest, LIMIT)
}

/// What the name of a running copy moved out of the way starts with.
pub(crate) const MOVED_ASIDE: &str = "tauminus.old-";

/// [`put`] with what `source` holds.
pub(crate) fn replace(source: &Path, target: &Path) -> io::Result<Option<PathBuf>> {
    put(&fs::read(source)?, target)
}

/// Puts a program of `bytes` at `target`, whole or not at all, unless it is
/// there already. The folder is the user's to write: every other file made
/// here gets a new name, created so that nothing already there is opened, and
/// none is removed by its name. Gives where a copy that runs was moved, which
/// only the caller may remove.
pub(crate) fn put(bytes: &[u8], target: &Path) -> io::Result<Option<PathBuf>> {
    if fs::read(target).is_ok_and(|now| now == bytes) {
        #[cfg(windows)]
        return Ok(None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            if fs::metadata(target)?.permissions().mode() & 0o100 != 0 {
                return Ok(None);
            }
            // Replace the file instead of changing permissions through a link.
        }
    }
    let folder = target.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(folder)?;
    let mut new = tempfile::Builder::new()
        .prefix("tauminus.new-")
        .tempfile_in(folder)?;
    new.write_all(bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        new.as_file()
            .set_permissions(fs::Permissions::from_mode(0o700))?;
    }
    match new.into_temp_path().persist(target) {
        Ok(()) => Ok(None),
        // Windows does not overwrite a program that runs, and lets it move.
        Err(refused) if cfg!(windows) && target.exists() => {
            // The empty file holds the name until the old copy takes it.
            let aside = tempfile::Builder::new()
                .prefix(MOVED_ASIDE)
                .tempfile_in(folder)?
                .into_temp_path();
            fs::rename(target, &aside)?;
            let aside = aside.keep()?;
            if let Err(error) = refused.path.persist(target) {
                let _ = fs::rename(&aside, target);
                return Err(error.error);
            }
            Ok(Some(aside))
        }
        Err(refused) => Err(refused.error),
    }
}

/// Stands in until the agent calls are joined to the app (#1187).
struct NotJoined;

impl CallHandler for NotJoined {
    fn call(&self, _caller: SessionId, _call: Call) -> BoxFuture<'_, Result<Reply, CallError>> {
        Box::pin(async {
            Err(CallError::new(
                ErrorCode::Failed,
                "This build of Tauminus does not answer agent calls yet.",
            ))
        })
    }
}

/// Listens for the command and says where. `None` when it cannot: the
/// terminals open all the same.
fn listen(home: &Path, data: &Path) -> Option<String> {
    let bound = tauri::async_runtime::block_on(async { Endpoint::bind(home, data) });
    match bound {
        Ok(endpoint) => {
            let address = endpoint.address().to_owned();
            tauri::async_runtime::spawn(endpoint.serve(Arc::new(NotJoined)));
            Some(address)
        }
        Err(error) => {
            error!(%error, "tauminus commands cannot reach the app");
            None
        }
    }
}

/// What local terminals are told. Also manages the installed command as app
/// state. A test listens nowhere.
pub(crate) fn set_up<R: tauri::Runtime>(
    app: &tauri::App<R>,
    data: &Path,
    home: Option<&Path>,
) -> CallSetup {
    let helper = helper(app.path().resource_dir().ok(), data);
    crate::command_line::manage(app, data, home, Arc::clone(&helper));
    let listening = home.filter(|_| !cfg!(test));
    CallSetup {
        endpoint: listening.and_then(|home| listen(home, data)),
        helper: Arc::new(move || helper()?.into_os_string().into_string().ok()),
        home: home.and_then(Path::to_str).map(str::to_owned),
        rejoin: None,
    }
}

#[cfg(all(test, windows))]
mod tests {
    use tauminus_app::ports::sha256_hex;

    use super::*;

    #[test]
    fn the_helper_follows_a_relocated_profile_but_never_a_link_at_bin() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        fs::write(&source, "helper").unwrap();
        let digest = sha256_hex(b"helper");
        let real = root.path().join("moved");
        fs::create_dir(&real).unwrap();
        let link = root.path().join("local");
        let made = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .arg(&link)
            .arg(&real)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(made.success());
        let image = verified_copy(&source, &digest, &link.join("bin")).unwrap();
        assert_eq!(
            image.path(),
            real.join("bin").join(&digest[..16]).join(NAME)
        );
        assert!(verified_copy(&source, &digest, &link).is_err());
        assert!(!real.join(&digest[..16]).exists());
    }

    #[test]
    fn the_helper_runs_from_a_checked_copy_in_a_folder_of_its_build() {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("source");
        fs::write(&source, "helper").unwrap();
        let digest = sha256_hex(b"helper");
        let bin = folder.path().join("bin");
        let copy = bin.join(&digest[..16]).join("tauminus.exe");
        let image = verified_copy(&source, &digest, &bin).unwrap();
        assert_eq!(image.path(), copy);
        // Pinned: nothing changes it while the app holds it.
        assert!(fs::write(&copy, "other").is_err());
        drop(image);
        // One that changed meanwhile is made again from the resource.
        fs::write(&copy, "other").unwrap();
        drop(verified_copy(&source, &digest, &bin).unwrap());
        assert_eq!(fs::read_to_string(&copy).unwrap(), "helper");
        // A resource that is not the pinned one is not used.
        assert!(verified_copy(&source, &sha256_hex(b"other"), &bin).is_err());
    }
}

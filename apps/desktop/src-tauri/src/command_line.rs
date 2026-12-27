// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `tauminus` command the user installs on `PATH` (#1187).
//!
//! It is a second copy of the build's helper at `bin/tauminus[.exe]` in the
//! app's data, so its path stays the same across updates. Each write records
//! the copy's SHA-256 digest beside it in `<copy>.sha256`, so Tauminus only
//! replaces or removes a copy it wrote. Windows adds `bin` to the user's
//! `Path`; Unix links the copy into `~/.local/bin`, and both change only what
//! is Tauminus's own.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use sha2::{Digest as _, Sha256};
use specta::Type;
use tauri::Manager as _;
use tracing::warn;

use crate::call_setup::{Helper, NAME, replace};
use crate::ipc::{CommandError, ErrorCode};

#[cfg(unix)]
mod unix;
#[cfg(any(windows, test))]
mod windows;

/// Where the user's shells find the command. Tests put a fake here, so that
/// none touches the user's own `Path` or home folder.
trait UserShells: Send + Sync {
    /// Whether they find `copy`.
    fn finds(&self, copy: &Path) -> Result<bool, String>;
    fn add(&self, copy: &Path) -> Result<(), String>;
    /// Removes what [`Self::add`] made for `copy`, and nothing else.
    fn remove(&self, copy: &Path) -> Result<(), String>;
    /// What may keep an installed command from being found.
    fn warning(&self) -> Option<String>;
}

/// The installed command.
pub(crate) struct CommandLine {
    /// The copy at its stable path.
    copy: PathBuf,
    helper: Helper,
    shells: Box<dyn UserShells>,
    /// One change at a time.
    changing: Mutex<()>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CommandLineView {
    installed: bool,
    /// What may keep the shell from finding an installed command.
    warning: Option<String>,
}

struct FirstUndo {
    prev_record: Option<Vec<u8>>,
    record_existed: bool,
    created_dirs: Vec<PathBuf>,
}

impl CommandLine {
    fn record(&self) -> PathBuf {
        let mut path = self.copy.clone().into_os_string();
        path.push(".sha256");
        PathBuf::from(path)
    }

    /// Returns the copy and record when the copy exists and matches the digest
    /// Tauminus recorded.
    fn owned(&self) -> Option<(Vec<u8>, String)> {
        let copy = fs::read(&self.copy).ok()?;
        let record = fs::read_to_string(self.record()).ok()?;
        (record.trim() == digest_hex(&copy)).then_some((copy, record))
    }

    fn is_ours(&self) -> bool {
        self.owned().is_some()
    }

    fn view(&self) -> Result<CommandLineView, String> {
        let installed = self.shells.finds(&self.copy)? && self.is_ours();
        Ok(CommandLineView {
            installed,
            warning: self.shells.warning().filter(|_| installed),
        })
    }

    fn helper_path(&self) -> Result<PathBuf, String> {
        (self.helper)().ok_or_else(|| "This build of Tauminus has no helper to install.".to_owned())
    }

    fn write_failed(&self, error: &io::Error) -> String {
        format!("{} could not be written: {error}.", self.copy.display())
    }

    fn write_record(&self, bytes: &[u8]) -> Result<(), String> {
        let path = self.record();
        fs::write(&path, digest_hex(bytes))
            .map_err(|error| format!("{} could not be written: {error}.", path.display()))
    }

    fn restore_owned(&self, copy: &[u8], record: &str) {
        if fs::read(&self.copy).ok().as_deref() != Some(copy) {
            let _ = fs::write(&self.copy, copy);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                let _ = fs::set_permissions(&self.copy, fs::Permissions::from_mode(0o700));
            }
        }
        if fs::read_to_string(self.record()).ok().as_deref() != Some(record) {
            let _ = fs::write(self.record(), record);
        }
    }

    fn undo_first(&self, undo: &FirstUndo) {
        let _ = fs::remove_file(&self.copy);
        if let Some(bytes) = &undo.prev_record {
            let _ = fs::write(self.record(), bytes);
        } else if !undo.record_existed {
            let _ = fs::remove_file(self.record());
        }
        undo_dirs(&undo.created_dirs);
    }

    /// Replaces our owned copy and updates its record, restoring both on error.
    fn replace_owned(
        &self,
        helper: &Path,
        prev_copy: &[u8],
        prev_record: &str,
    ) -> Result<(), String> {
        replace(helper, &self.copy).map_err(|error| self.write_failed(&error))?;
        let recorded = fs::read(&self.copy)
            .map_err(|error| self.write_failed(&error))
            .and_then(|bytes| self.write_record(&bytes));
        if let Err(error) = recorded {
            self.restore_owned(prev_copy, prev_record);
            return Err(error);
        }
        Ok(())
    }

    /// Writes `bytes` to a brand-new copy without overwriting anything.
    fn create_copy(&self, bytes: &[u8]) -> Result<(), String> {
        use std::io::Write as _;

        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o700);
        }
        let mut file = match options.open(&self.copy) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                return Err(format!(
                    "{} is already there and is not Tauminus's. Move it and try again.",
                    self.copy.display()
                ));
            }
            Err(error) => return Err(self.write_failed(&error)),
        };
        let written = (|| -> io::Result<()> {
            file.write_all(bytes)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                file.set_permissions(fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        })();
        drop(file);
        if let Err(error) = written {
            let _ = fs::remove_file(&self.copy);
            return Err(self.write_failed(&error));
        }
        Ok(())
    }

    /// Creates the first copy and its record without overwriting anything
    /// already there, returning what a failed shell update must undo.
    fn create_first(&self, helper: &Path) -> Result<FirstUndo, String> {
        let bytes = fs::read(helper).map_err(|error| self.write_failed(&error))?;
        let folder = self
            .copy
            .parent()
            .ok_or_else(|| self.write_failed(&io::Error::from(io::ErrorKind::InvalidInput)))?;
        let prev_record = fs::read(self.record()).ok();
        let record_existed = prev_record.is_some() || fs::symlink_metadata(self.record()).is_ok();
        let undo = FirstUndo {
            prev_record,
            record_existed,
            created_dirs: missing_ancestors(folder),
        };
        if let Err(error) = fs::create_dir_all(folder) {
            undo_dirs(&undo.created_dirs);
            return Err(self.write_failed(&error));
        }
        if let Err(error) = self.create_copy(&bytes) {
            undo_dirs(&undo.created_dirs);
            return Err(error);
        }
        if let Err(error) = self.write_record(&bytes) {
            self.undo_first(&undo);
            return Err(error);
        }
        Ok(undo)
    }

    fn install(&self) -> Result<CommandLineView, String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let helper = self.helper_path()?;
        if let Some((prev_copy, prev_record)) = self.owned() {
            self.replace_owned(&helper, &prev_copy, &prev_record)?;
            if let Err(error) = self.shells.add(&self.copy) {
                self.restore_owned(&prev_copy, &prev_record);
                return Err(error);
            }
        } else {
            let undo = self.create_first(&helper)?;
            if let Err(error) = self.shells.add(&self.copy) {
                self.undo_first(&undo);
                return Err(error);
            }
        }
        self.view()
    }

    fn remove(&self) -> Result<CommandLineView, String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        self.shells.remove(&self.copy)?;
        // If the copy runs right now, its record stays so a later install knows it.
        if self.is_ours() && fs::remove_file(&self.copy).is_ok() {
            let _ = fs::remove_file(self.record());
        }
        self.view()
    }

    /// Brings an installed command up to this build.
    fn refresh(&self) -> Result<(), String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.shells.finds(&self.copy)? {
            return Ok(());
        }
        let Some((prev_copy, prev_record)) = self.owned() else {
            return Ok(());
        };
        let helper = self.helper_path()?;
        self.replace_owned(&helper, &prev_copy, &prev_record)
    }
}

fn digest_hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;

    let mut hex = String::with_capacity(64);
    for byte in Sha256::digest(bytes) {
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

/// Ancestors from `folder` upward that do not exist yet, innermost first.
fn missing_ancestors(folder: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut current = Some(folder);
    while let Some(path) = current.filter(|path| !path.as_os_str().is_empty()) {
        if path.exists() {
            break;
        }
        missing.push(path.to_path_buf());
        current = path.parent();
    }
    missing
}

fn undo_dirs(dirs: &[PathBuf]) {
    for dir in dirs {
        let _ = fs::remove_dir(dir);
    }
}

/// Stands for shells that cannot be reached, and says why.
struct NoShells(&'static str);

impl UserShells for NoShells {
    fn finds(&self, _copy: &Path) -> Result<bool, String> {
        Err(self.0.to_owned())
    }

    fn add(&self, _copy: &Path) -> Result<(), String> {
        Err(self.0.to_owned())
    }

    fn remove(&self, _copy: &Path) -> Result<(), String> {
        Err(self.0.to_owned())
    }

    fn warning(&self) -> Option<String> {
        None
    }
}

/// This user's shells. A test reaches neither the user's `Path` nor the home
/// folder.
fn user_shells(home: Option<&Path>) -> Box<dyn UserShells> {
    if cfg!(test) {
        return Box::new(NoShells("Tests leave the user's shells alone."));
    }
    #[cfg(unix)]
    {
        match home {
            Some(home) => Box::new(unix::LocalBin::new(home, std::env::var_os("PATH"))),
            None => Box::new(NoShells("The home folder is not known.")),
        }
    }
    #[cfg(windows)]
    {
        let _ = home;
        Box::new(windows::UserPath(windows::Registry))
    }
}

/// Manages the installed command as app state, and brings it up to this build.
pub(crate) fn manage<R: tauri::Runtime>(
    app: &tauri::App<R>,
    data: &Path,
    home: Option<&Path>,
    helper: Helper,
) {
    let command = Arc::new(CommandLine {
        copy: data.join("bin").join(NAME),
        helper,
        shells: user_shells(home),
        changing: Mutex::default(),
    });
    app.manage(Arc::clone(&command));
    if !cfg!(test) {
        tauri::async_runtime::spawn_blocking(move || {
            if let Err(error) = command.refresh() {
                warn!(%error, "the installed tauminus command was not updated");
            }
        });
    }
}

type State<'a> = tauri::State<'a, Arc<CommandLine>>;

/// Runs `work` off the async workers: it reads and writes files.
async fn change(
    command: Arc<CommandLine>,
    work: fn(&CommandLine) -> Result<CommandLineView, String>,
) -> Result<CommandLineView, CommandError> {
    let failed = |why: String| CommandError::new(ErrorCode::Internal, why);
    tauri::async_runtime::spawn_blocking(move || work(&command))
        .await
        .map_err(|error| failed(error.to_string()))?
        .map_err(failed)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn command_line_status(state: State<'_>) -> Result<CommandLineView, CommandError> {
    change(Arc::clone(&state), CommandLine::view).await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn command_line_install(
    state: State<'_>,
) -> Result<CommandLineView, CommandError> {
    change(Arc::clone(&state), CommandLine::install).await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn command_line_remove(state: State<'_>) -> Result<CommandLineView, CommandError> {
    change(Arc::clone(&state), CommandLine::remove).await
}

#[cfg(test)]
mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `tauminus` command the user installs on `PATH` (#1187).
//!
//! It is a second copy of the build's helper at `bin/tauminus[.exe]` in the
//! app's data, so its path stays the same across updates. Windows adds `bin` to
//! the user's `Path`; Unix links the copy into `~/.local/bin`. Both change only
//! what is Tauminus's own.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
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

impl CommandLine {
    fn view(&self) -> Result<CommandLineView, String> {
        let installed = self.shells.finds(&self.copy)? && self.copy.is_file();
        Ok(CommandLineView {
            installed,
            warning: self.shells.warning().filter(|_| installed),
        })
    }

    /// Copies this build's helper to the stable path.
    fn place(&self) -> Result<(), String> {
        let helper = (self.helper)().ok_or("This build of Tauminus has no helper to install.")?;
        replace(&helper, &self.copy)
            .map_err(|error| format!("{} could not be written: {error}.", self.copy.display()))
    }

    fn install(&self) -> Result<CommandLineView, String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        self.place()?;
        self.shells.add(&self.copy)?;
        self.view()
    }

    fn remove(&self) -> Result<CommandLineView, String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        self.shells.remove(&self.copy)?;
        // A copy that runs right now stays until a later install replaces it.
        let _ = fs::remove_file(&self.copy);
        self.view()
    }

    /// Brings an installed command up to this build.
    fn refresh(&self) -> Result<(), String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        if self.shells.finds(&self.copy)? {
            self.place()?;
        }
        Ok(())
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

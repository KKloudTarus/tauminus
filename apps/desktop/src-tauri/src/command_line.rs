// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `tauminus` command the user installs on `PATH` (#1187).
//!
//! It is a second copy of the build's helper at `bin/tauminus[.exe]` in the
//! app's data, so its path stays the same across updates. The user can write
//! that folder, so a name alone makes no file Tauminus's: `<copy>.sha256`
//! records the copy's SHA-256 digest, the old copies an update moved aside and
//! the `Path` entry or link Install added, and Tauminus only replaces or
//! removes what the record names and still matches. Windows adds `bin` to the
//! user's `Path`; Unix links the copy into `~/.local/bin`, and both change only
//! what is Tauminus's own.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use serde::Serialize;
use sha2::{Digest as _, Sha256};
use specta::Type;
use tauri::Manager as _;
use tracing::warn;

use crate::call_setup::{Helper, MOVED_ASIDE, NAME, put, replace};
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
    /// Gives what it added where the user makes changes too, which only the
    /// record can tell from theirs later.
    fn add(&self, copy: &Path) -> Result<Option<Added>, String>;
    /// Removes what [`Self::add`] made for `copy`, and nothing else: only
    /// `entry`, which the record kept, and the list it is in when `made` says
    /// that Install made it and nothing else is in it.
    fn remove(&self, copy: &Path, entry: Option<&str>, made: bool) -> Result<(), String>;
    /// What still leads to `copy` when [`Self::remove`] left it.
    fn left(&self, copy: &Path) -> String;
    /// What may keep an installed command from being found.
    fn warning(&self) -> Option<String>;
}

/// What [`UserShells::add`] made where the user makes changes too.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Added {
    /// The entry as it was written, or what identifies the link. One line.
    entry: String,
    /// There was no list before.
    made: bool,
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
    /// What may keep the shell from finding an installed command, or what
    /// Remove left.
    warning: Option<String>,
}

/// The second line of a record, which no checksum file of anyone else has.
const MARK: &str = "tauminus command";

/// What `<copy>.sha256` says Tauminus made.
#[derive(Debug, Clone, Default)]
struct Record {
    /// The digest of the copy.
    copy: String,
    /// It has [`MARK`]. An earlier build wrote the digest alone, which counts
    /// only beside its copy.
    marked: bool,
    /// What [`Added::entry`] said of the `Path` entry or link Install added.
    entry: Option<String>,
    /// Install made the user's `Path` value too.
    made: bool,
    /// Old copies moved aside while they ran, by file name and digest.
    old: Vec<(String, String)>,
}

impl Record {
    /// Remembers a copy with this `digest` that was moved `aside`.
    fn moved(&mut self, aside: &Path, digest: Option<String>) {
        let name = aside.file_name().and_then(|name| name.to_str());
        if let (Some(name), Some(digest)) = (name, digest) {
            self.old.push((name.to_owned(), digest));
        }
    }

    /// `None` for text that is not a record.
    fn parse(text: &str) -> Option<Self> {
        let is_digest =
            |text: &str| text.len() == 64 && text.bytes().all(|byte| byte.is_ascii_hexdigit());
        let mut lines = text.lines();
        let mut record = Self {
            copy: lines.next()?.trim().to_owned(),
            ..Self::default()
        };
        if !is_digest(&record.copy) {
            return None;
        }
        match lines.next() {
            None => return Some(record),
            Some(MARK) => record.marked = true,
            Some(_) => return None,
        }
        for line in lines {
            if let Some(entry) = line.strip_prefix("path ") {
                record.entry = Some(entry.to_owned());
                continue;
            }
            if line == "made path" {
                record.made = true;
                continue;
            }
            let (digest, name) = line.strip_prefix("old ")?.split_once(' ')?;
            // Only a name an update gives, beside the copy.
            if !is_digest(digest) || !name.starts_with(MOVED_ASIDE) || name.contains(['/', '\\']) {
                return None;
            }
            record.old.push((name.to_owned(), digest.to_owned()));
        }
        Some(record)
    }

    fn text(&self) -> String {
        let mut text = format!("{}\n{MARK}", self.copy);
        if let Some(entry) = &self.entry {
            let _ = write!(text, "\npath {entry}");
        }
        if self.made {
            text.push_str("\nmade path");
        }
        for (name, digest) in &self.old {
            let _ = write!(text, "\nold {digest} {name}");
        }
        text
    }
}

/// Whether the file at `path` is there with `digest`.
fn has(path: &Path, digest: &str) -> bool {
    fs::read(path).is_ok_and(|bytes| digest_hex(&bytes) == digest)
}

fn foreign(path: &Path) -> String {
    format!(
        "{} is already there and is not Tauminus's. Move it and try again.",
        path.display()
    )
}

struct FirstUndo {
    previous_record: Option<String>,
    created_dirs: Vec<PathBuf>,
}

impl CommandLine {
    fn record(&self) -> PathBuf {
        let mut path = self.copy.clone().into_os_string();
        path.push(".sha256");
        PathBuf::from(path)
    }

    /// The record when Tauminus wrote it: one marked so, or a bare digest of
    /// the copy beside it.
    fn recorded(&self) -> Option<Record> {
        let record = Record::parse(&fs::read_to_string(self.record()).ok()?)?;
        (record.marked || has(&self.copy, &record.copy)).then_some(record)
    }

    /// Returns the copy and record when the copy exists and matches the digest
    /// Tauminus recorded.
    fn owned(&self) -> Option<(Vec<u8>, Record)> {
        let copy = fs::read(&self.copy).ok()?;
        let record = self.recorded()?;
        (record.copy == digest_hex(&copy)).then_some((copy, record))
    }

    fn is_ours(&self) -> bool {
        self.owned().is_some()
    }

    /// Removes the old copies the record names that no longer run. One that
    /// changed is not Tauminus's any more, and stays.
    fn sweep(&self, record: &mut Record) {
        record.old.retain(|(name, digest)| {
            let old = self.copy.with_file_name(name);
            has(&old, digest) && fs::remove_file(&old).is_err()
        });
    }

    fn view(&self) -> Result<CommandLineView, String> {
        let installed = self.shells.finds(&self.copy)? && self.is_ours();
        Ok(CommandLineView {
            installed,
            warning: self.shells.warning().filter(|_| installed),
        })
    }

    /// What Settings shows: never the middle of a change, as at start.
    fn status(&self) -> Result<CommandLineView, String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        self.view()
    }

    fn helper_path(&self) -> Result<PathBuf, String> {
        (self.helper)().ok_or_else(|| "This build of Tauminus has no helper to install.".to_owned())
    }

    fn write_failed(&self, error: &io::Error) -> String {
        format!("{} could not be written: {error}.", self.copy.display())
    }

    /// Replaces a record that is Tauminus's with a whole new file, so that a
    /// stop in the middle leaves the one before.
    fn write_record(&self, record: &Record) -> Result<(), String> {
        let path = self.record();
        let failed =
            |error: io::Error| format!("{} could not be written: {error}.", path.display());
        let folder = path
            .parent()
            .ok_or_else(|| failed(io::ErrorKind::InvalidInput.into()))?;
        let mut new = tempfile::Builder::new()
            .prefix("tauminus.record-")
            .tempfile_in(folder)
            .map_err(failed)?;
        new.write_all(record.text().as_bytes()).map_err(failed)?;
        new.as_file().sync_all().map_err(failed)?;
        new.persist(&path).map_err(|error| failed(error.error))?;
        Ok(())
    }

    /// Records a first copy, in a new file or in a record Tauminus wrote.
    /// Gives the record and the text that was there.
    fn claim_record(&self, copy: &str) -> Result<(Record, Option<String>), String> {
        let path = self.record();
        let mut record = Record {
            copy: copy.to_owned(),
            marked: true,
            ..Record::default()
        };
        let failed =
            |error: io::Error| format!("{} could not be written: {error}.", path.display());
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                if let Err(error) = file.write_all(record.text().as_bytes()) {
                    drop(file);
                    let _ = fs::remove_file(&path);
                    return Err(failed(error));
                }
                Ok((record, None))
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                let previous = fs::read_to_string(&path).ok();
                let ours = previous.as_deref().and_then(Record::parse);
                let Some(ours) = ours.filter(|record| record.marked) else {
                    return Err(foreign(&path));
                };
                record.entry = ours.entry;
                record.made = ours.made;
                record.old = ours.old;
                self.write_record(&record)?;
                Ok((record, previous))
            }
            Err(error) => Err(failed(error)),
        }
    }

    /// Puts the previous copy back, or leaves the current one whole, and
    /// records what is at the path then.
    fn restore_owned(&self, copy: &[u8], record: &Record) {
        let mut record = record.clone();
        let current = fs::read(&self.copy).ok();
        if let Ok(Some(aside)) = put(copy, &self.copy) {
            record.moved(&aside, current.map(|bytes| digest_hex(&bytes)));
        }
        if let Ok(now) = fs::read(&self.copy) {
            record.copy = digest_hex(&now);
            let _ = self.write_record(&record);
        }
    }

    fn undo_first(&self, undo: &FirstUndo) {
        let _ = fs::remove_file(&self.copy);
        let _ = match &undo.previous_record {
            Some(text) => fs::write(self.record(), text),
            None => fs::remove_file(self.record()),
        };
        undo_dirs(&undo.created_dirs);
    }

    /// Replaces our owned copy and updates its record, restoring both on error.
    fn replace_owned(
        &self,
        helper: &Path,
        previous_copy: &[u8],
        previous: &Record,
    ) -> Result<Record, String> {
        let aside = replace(helper, &self.copy).map_err(|error| self.write_failed(&error))?;
        let mut record = previous.clone();
        record.marked = true;
        if let Some(aside) = aside {
            record.moved(&aside, Some(previous.copy.clone()));
        }
        let recorded = fs::read(&self.copy)
            .map_err(|error| self.write_failed(&error))
            .and_then(|bytes| {
                record.copy = digest_hex(&bytes);
                self.sweep(&mut record);
                self.write_record(&record)
            });
        if let Err(error) = recorded {
            self.restore_owned(previous_copy, previous);
            return Err(error);
        }
        Ok(record)
    }

    /// Writes `bytes` to a brand-new copy without overwriting anything.
    fn create_copy(&self, bytes: &[u8]) -> Result<(), String> {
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
                return Err(foreign(&self.copy));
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
    /// that is not Tauminus's, returning what a failed shell update must undo.
    fn create_first(&self, helper: &Path) -> Result<(FirstUndo, Record), String> {
        let bytes = fs::read(helper).map_err(|error| self.write_failed(&error))?;
        let folder = self
            .copy
            .parent()
            .ok_or_else(|| self.write_failed(&io::Error::from(io::ErrorKind::InvalidInput)))?;
        let created_dirs = missing_ancestors(folder);
        if let Err(error) = fs::create_dir_all(folder) {
            undo_dirs(&created_dirs);
            return Err(self.write_failed(&error));
        }
        if let Err(error) = self.create_copy(&bytes) {
            undo_dirs(&created_dirs);
            return Err(error);
        }
        match self.claim_record(&digest_hex(&bytes)) {
            Ok((record, previous_record)) => Ok((
                FirstUndo {
                    previous_record,
                    created_dirs,
                },
                record,
            )),
            Err(error) => {
                let _ = fs::remove_file(&self.copy);
                undo_dirs(&created_dirs);
                Err(error)
            }
        }
    }

    /// Makes the shells find the copy, and records what that added.
    fn add_to_shells(&self, record: &Record) -> Result<(), String> {
        let Some(Added { entry, made }) = self.shells.add(&self.copy)? else {
            return Ok(());
        };
        let record = Record {
            entry: Some(entry.clone()),
            made,
            ..record.clone()
        };
        self.write_record(&record).inspect_err(|_| {
            let _ = self.shells.remove(&self.copy, Some(&entry), made);
        })
    }

    fn install(&self) -> Result<CommandLineView, String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let helper = self.helper_path()?;
        if let Some((previous_copy, previous)) = self.owned() {
            let record = self.replace_owned(&helper, &previous_copy, &previous)?;
            if let Err(error) = self.add_to_shells(&record) {
                self.restore_owned(&previous_copy, &record);
                return Err(error);
            }
        } else {
            let (undo, record) = self.create_first(&helper)?;
            if let Err(error) = self.add_to_shells(&record) {
                self.undo_first(&undo);
                return Err(error);
            }
        }
        self.view()
    }

    fn remove(&self) -> Result<CommandLineView, String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        let record = self.recorded();
        let entry = record.as_ref().and_then(|record| record.entry.as_deref());
        let made = record.as_ref().is_some_and(|record| record.made);
        self.shells.remove(&self.copy, entry, made)?;
        if let Some(mut record) = record {
            record.entry = None;
            record.made = false;
            // A copy that runs right now stays, and its record with it, so
            // that a later install knows it.
            let gone = if self.is_ours() {
                fs::remove_file(&self.copy).is_ok()
            } else {
                fs::symlink_metadata(&self.copy)
                    .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
            };
            self.sweep(&mut record);
            if gone && record.old.is_empty() {
                let _ = fs::remove_file(self.record());
            } else {
                let _ = self.write_record(&record);
            }
        }
        let mut view = self.view()?;
        // What still leads to the copy is not what Install added.
        if self.shells.finds(&self.copy)? {
            view.warning = Some(format!(
                "{} stays: Tauminus has no record of adding it.",
                self.shells.left(&self.copy)
            ));
        }
        Ok(view)
    }

    /// Brings an installed command up to this build.
    fn refresh(&self) -> Result<(), String> {
        let _one = self.changing.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.shells.finds(&self.copy)? {
            return Ok(());
        }
        let Some((previous_copy, previous)) = self.owned() else {
            return Ok(());
        };
        let helper = self.helper_path()?;
        self.replace_owned(&helper, &previous_copy, &previous)
            .map(drop)
    }
}

fn digest_hex(bytes: &[u8]) -> String {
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

    fn add(&self, _copy: &Path) -> Result<Option<Added>, String> {
        Err(self.0.to_owned())
    }

    fn remove(&self, _copy: &Path, _entry: Option<&str>, _made: bool) -> Result<(), String> {
        Err(self.0.to_owned())
    }

    fn left(&self, copy: &Path) -> String {
        copy.display().to_string()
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
    change(Arc::clone(&state), CommandLine::status).await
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

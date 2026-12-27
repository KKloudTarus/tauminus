// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The console host Tauminus ships for Windows (#1181): the pins of its files
//! and the one check of them, for the app's own terminals and for a holder's
//! (ADR 0053). It opens nothing itself: the caller says where the files are and
//! opens them.

use std::fmt::Write as _;
use std::io::{self, Read};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};

/// The folder in the app's resources, laid out as in the repository.
pub const FOLDER: &str = "console-host";

/// The pins, compiled in. build.rs and release.yml read the same file.
const SUMS: &str = include_str!("../../../apps/desktop/src-tauri/console-host/SHA256SUMS");

/// Each pinned SHA-256 and its file, relative to [`FOLDER`].
pub fn pins() -> impl Iterator<Item = (&'static str, &'static str)> {
    SUMS.lines().filter_map(|line| line.split_once(" *"))
}

/// Where the pinned `name` lies for a holder: in `folder`, the folder of its
/// program, under its file name alone.
#[must_use]
pub fn beside_program(folder: &Path, name: &str) -> PathBuf {
    folder.join(Path::new(name).file_name().unwrap_or_default())
}

/// Opens each pinned file where `place` puts its name and hashes what was
/// opened. Refuses files that do not resolve to their names in one folder.
/// Gives the path of the library where it was opened, and what was opened.
///
/// `open` gives the file and the path it is at, without links. It must keep the
/// file from being written, replaced or removed for as long as it lives.
///
/// # Errors
/// A file that cannot be opened or read, or that is not the pinned one.
pub fn hold_pinned<F: Read>(
    place: impl Fn(&str) -> PathBuf,
    mut open: impl FnMut(&Path) -> io::Result<(F, PathBuf)>,
) -> io::Result<(PathBuf, Vec<F>)> {
    let mut library = None;
    let mut held = Vec::new();
    let mut folder = None;
    for (pin, name) in pins() {
        let path = place(name);
        let named =
            |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", path.display()));
        let (mut file, real) = open(&path).map_err(named)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(named)?;
        let mut hash = String::with_capacity(64);
        for byte in Sha256::digest(&bytes) {
            write!(hash, "{byte:02x}").map_err(io::Error::other)?;
        }
        if hash != pin {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("{} does not have the pinned SHA-256", path.display()),
            ));
        }
        if !beside(&mut folder, Path::new(name), &real) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "{} leads to {}, not under its name beside the other pinned file",
                    path.display(),
                    real.display()
                ),
            ));
        }
        if Path::new(name).extension().is_some_and(|end| end == "dll") {
            library = Some(real);
        }
        held.push(file);
    }
    let library = library.ok_or_else(|| io::Error::other("no library is pinned"))?;
    Ok((library, held))
}

/// Whether `real`, where the pinned `name` resolved to, has that name and lies
/// in the folder of those before it: the loader starts `OpenConsole.exe`
/// beside the library it loads.
fn beside(folder: &mut Option<PathBuf>, name: &Path, real: &Path) -> bool {
    let named = real
        .file_name()
        .zip(name.file_name())
        .is_some_and(|(found, pinned)| found.eq_ignore_ascii_case(pinned));
    real.parent()
        .is_some_and(|parent| named && folder.get_or_insert_with(|| parent.to_owned()) == parent)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The loader starts the host beside the library, so the file checked and
    /// the file started are the same only when both resolve to one folder.
    #[test]
    fn the_pinned_files_resolve_to_their_names_in_one_folder() {
        let resolve = |found: [&str; 2]| {
            let mut folder = None;
            found
                .iter()
                .zip(["v/conpty.dll", "v/OpenConsole.exe"])
                .all(|(real, name)| beside(&mut folder, Path::new(name), Path::new(real)))
        };
        assert!(resolve([
            r"\\?\C:\a\conpty.dll",
            r"\\?\C:\a\openconsole.exe"
        ]));
        for split in [
            [r"\\?\C:\b\conpty.dll", r"\\?\C:\a\OpenConsole.exe"],
            [r"\\?\C:\a\conpty.dll", r"\\?\C:\b\OpenConsole.exe"],
            [r"\\?\C:\a\other.dll", r"\\?\C:\a\OpenConsole.exe"],
            [r"\\?\C:\a\conpty.dll", r"\\?\C:\a\host.exe"],
        ] {
            assert!(!resolve(split), "{split:?}");
        }
    }
}

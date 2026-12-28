// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The console host Tauminus ships for Windows (#1181): the pins of its files
//! and the one check of what a caller found for them, for the app's own
//! terminals and for a holder's (ADR 0053). It opens and reads nothing: each
//! caller has the pins compiled in, opens the files where it keeps them, reads
//! at most [`MAX_BYTES`] of each through a handle it holds until the host has
//! started, and gives here what it found.

use std::fmt;
use std::path::{Path, PathBuf};

/// The most a caller reads of a pinned file: more than either file has.
pub const MAX_BYTES: u64 = 16 << 20;

/// Each pinned SHA-256 and its file in `manifest`, a `SHA256SUMS` with a
/// `hash *name` line for each, in its order.
pub fn pins(manifest: &str) -> impl Iterator<Item = (&str, &str)> {
    manifest.lines().filter_map(|line| line.split_once(" *"))
}

/// What a caller found for one pin.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// Where it looked.
    pub asked: PathBuf,
    /// Where the file it opened is, without links.
    pub real: PathBuf,
    /// The SHA-256 of what it read through the handle it holds, in hex.
    pub sha256: String,
}

/// Why the files found are not the pinned ones.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The file found at `0` has another SHA-256.
    Changed(PathBuf),
    /// The file found at `asked` is at `real`, which is not its name in the
    /// folder of those before it.
    Apart { asked: PathBuf, real: PathBuf },
    /// Not one file for each pin.
    Count,
    /// No pin names a library.
    NoLibrary,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Changed(path) => {
                write!(f, "{} does not have the pinned SHA-256", path.display())
            }
            Self::Apart { asked, real } => write!(
                f,
                "{} leads to {}, not under its name beside the other pinned file",
                asked.display(),
                real.display()
            ),
            Self::Count => f.write_str("not one file was found for each pin"),
            Self::NoLibrary => f.write_str("no library is pinned"),
        }
    }
}

impl std::error::Error for Refusal {}

/// Checks what was found for each pin of `manifest`, in its order, and gives
/// the path of the library, where it was opened.
///
/// # Errors
/// A file that is not the pinned one, or that does not resolve to its name in
/// the folder of the others.
pub fn check(manifest: &str, found: &[Found]) -> Result<PathBuf, Refusal> {
    if pins(manifest).count() != found.len() {
        return Err(Refusal::Count);
    }
    let mut library = None;
    let mut folder = None;
    for ((pin, name), found) in pins(manifest).zip(found) {
        if !found.sha256.eq_ignore_ascii_case(pin) {
            return Err(Refusal::Changed(found.asked.clone()));
        }
        if !beside(&mut folder, Path::new(name), &found.real) {
            return Err(Refusal::Apart {
                asked: found.asked.clone(),
                real: found.real.clone(),
            });
        }
        if Path::new(name).extension().is_some_and(|end| end == "dll") {
            library = Some(found.real.clone());
        }
    }
    library.ok_or(Refusal::NoLibrary)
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

    const MANIFEST: &str = "aa *v/conpty.dll\nbb *v/OpenConsole.exe\n";

    fn found(real: [&str; 2], sha256: [&str; 2]) -> Vec<Found> {
        real.iter()
            .zip(sha256)
            .map(|(real, sha256)| Found {
                asked: PathBuf::from(real),
                real: PathBuf::from(real),
                sha256: sha256.to_owned(),
            })
            .collect()
    }

    /// The loader starts the host beside the library, so the file checked and
    /// the file started are the same only when both resolve to one folder.
    #[test]
    fn the_pinned_files_resolve_to_their_names_in_one_folder() {
        let resolve = |real: [&str; 2]| check(MANIFEST, &found(real, ["aa", "bb"]));
        assert_eq!(
            resolve([r"\\?\C:\a\conpty.dll", r"\\?\C:\a\openconsole.exe"]),
            Ok(PathBuf::from(r"\\?\C:\a\conpty.dll"))
        );
        for split in [
            [r"\\?\C:\b\conpty.dll", r"\\?\C:\a\OpenConsole.exe"],
            [r"\\?\C:\a\conpty.dll", r"\\?\C:\b\OpenConsole.exe"],
            [r"\\?\C:\a\other.dll", r"\\?\C:\a\OpenConsole.exe"],
            [r"\\?\C:\a\conpty.dll", r"\\?\C:\a\host.exe"],
        ] {
            let refused = resolve(split).unwrap_err();
            assert!(matches!(refused, Refusal::Apart { .. }), "{split:?}");
            assert!(refused.to_string().contains("beside"), "{refused}");
        }
    }

    #[test]
    fn a_file_with_another_digest_is_named() {
        let real = [r"C:\a\conpty.dll", r"C:\a\OpenConsole.exe"];
        assert_eq!(
            check(MANIFEST, &found(real, ["AA", "bb"])),
            Ok(PathBuf::from(real[0]))
        );
        for digests in [["ab", "bb"], ["aa", "ba"]] {
            let refused = check(MANIFEST, &found(real, digests)).unwrap_err();
            let changed = if digests[0] == "aa" { real[1] } else { real[0] };
            assert_eq!(refused, Refusal::Changed(PathBuf::from(changed)));
            assert!(
                refused
                    .to_string()
                    .ends_with("does not have the pinned SHA-256"),
                "{refused}"
            );
        }
    }

    #[test]
    fn every_pin_needs_its_file_and_one_a_library() {
        let mut one = found([r"C:\a\conpty.dll", r"C:\a\OpenConsole.exe"], ["aa", "bb"]);
        one.pop();
        assert_eq!(check(MANIFEST, &one), Err(Refusal::Count));
        let hosts = "bb *v/OpenConsole.exe\n";
        assert_eq!(check(hosts, &one[..0]), Err(Refusal::Count));
        let only = found([r"C:\a\OpenConsole.exe", r"C:\a\x"], ["bb", "bb"]);
        assert_eq!(check(hosts, &only[..1]), Err(Refusal::NoLibrary));
    }
}

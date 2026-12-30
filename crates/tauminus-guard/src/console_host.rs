// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The console host the app ships (#1181), as a holder finds it: beside its
//! program, checked against the pins of this release and held from the check
//! until it ends (ADR 0053). The app puts the files there.

use std::io::{self, Read as _};
use std::path::{Path, PathBuf};

use sha2::{Digest as _, Sha256};
use tauminus_domain::console_host::{self, Found, MAX_BYTES};

use crate::windows_image::PinnedImage;

/// The pins of this release's console host, compiled in: build.rs, the app
/// and the release check read the same file.
pub const MANIFEST: &str = include_str!("../../../apps/desktop/src-tauri/console-host/SHA256SUMS");

/// Where the pinned `name` lies for a holder: in `folder`, the folder of its
/// program, under its file name alone.
#[must_use]
pub fn beside_program(folder: &Path, name: &str) -> PathBuf {
    folder.join(Path::new(name).file_name().unwrap_or_default())
}

/// Opens each pinned file beside the program in `folder`, denying writes and
/// deletion, reads at most [`MAX_BYTES`] of it through that handle and checks
/// them. Gives the library's path and the files, still held.
///
/// # Errors
/// A file that is missing, larger than any pinned one, or not the pinned one.
pub fn hold_beside(folder: &Path) -> io::Result<(PathBuf, Vec<PinnedImage>)> {
    let mut held = Vec::new();
    let mut found = Vec::new();
    for (_, name) in console_host::pins(MANIFEST) {
        let path = beside_program(folder, name);
        let named =
            |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", path.display()));
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.len() > MAX_BYTES) {
            return Err(named(io::Error::new(
                io::ErrorKind::InvalidData,
                "larger than any pinned file",
            )));
        }
        let mut image = PinnedImage::open(&path, MAX_BYTES).map_err(named)?;
        let sha256 = sha256_of(&mut image).map_err(named)?;
        // No link leads to what is opened so, so its path is the one asked for.
        found.push(Found {
            asked: path.clone(),
            real: path,
            sha256,
        });
        held.push(image);
    }
    let library = console_host::check(MANIFEST, &found)
        .map_err(|refused| io::Error::new(io::ErrorKind::InvalidData, refused.to_string()))?;
    Ok((library, held))
}

/// The SHA-256 of what `file` holds, in hex, read in pieces and refused past
/// [`MAX_BYTES`].
fn sha256_of(file: &mut impl io::Read) -> io::Result<String> {
    use std::fmt::Write as _;
    let mut hash = Sha256::new();
    let mut chunk = vec![0; 64 * 1024];
    let mut bounded = file.take(MAX_BYTES + 1);
    loop {
        let n = bounded.read(&mut chunk)?;
        if n == 0 {
            break;
        }
        hash.update(&chunk[..n]);
    }
    // Only a file larger than the limit uses up all it allows.
    if bounded.limit() == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "larger than any pinned file",
        ));
    }
    let mut hex = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(hex, "{byte:02x}").map_err(io::Error::other)?;
    }
    Ok(hex)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A folder with a copy of each shipped file beside where a program
    /// would be.
    fn beside_a_program() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let shipped =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../apps/desktop/src-tauri/console-host");
        for (_, name) in console_host::pins(MANIFEST) {
            std::fs::copy(shipped.join(name), beside_program(dir.path(), name)).unwrap();
        }
        dir
    }

    fn file(dir: &tempfile::TempDir, end: &str) -> PathBuf {
        let (_, name) = console_host::pins(MANIFEST)
            .find(|(_, name)| name.ends_with(end))
            .unwrap();
        beside_program(dir.path(), name)
    }

    fn refused(dir: &tempfile::TempDir, reason: &str) {
        let error = hold_beside(dir.path()).expect_err(reason).to_string();
        assert!(error.contains(reason), "{error:?} lacks {reason:?}");
    }

    #[test]
    fn the_pinned_files_are_checked_and_held_until_they_are_let_go() {
        let dir = beside_a_program();
        let (library, held) = hold_beside(dir.path()).unwrap();
        assert_eq!(library, file(&dir, "conpty.dll"));
        for end in ["conpty.dll", "OpenConsole.exe"] {
            let path = file(&dir, end);
            assert!(std::fs::write(&path, b"another").is_err(), "{end}");
            assert!(std::fs::remove_file(&path).is_err(), "{end}");
            assert!(
                std::fs::rename(&path, path.with_extension("old")).is_err(),
                "{end}"
            );
            assert!(std::fs::read(&path).is_ok(), "{end}");
        }
        drop(held);
        std::fs::remove_file(file(&dir, "conpty.dll")).unwrap();
    }

    #[test]
    fn a_missing_changed_or_oversized_file_is_refused() {
        for end in ["conpty.dll", "OpenConsole.exe"] {
            let dir = beside_a_program();
            std::fs::remove_file(file(&dir, end)).unwrap();
            refused(&dir, end);

            let dir = beside_a_program();
            let mut bytes = std::fs::read(file(&dir, end)).unwrap();
            *bytes.last_mut().unwrap() ^= 1;
            std::fs::write(file(&dir, end), bytes).unwrap();
            refused(&dir, &format!("{end} does not have the pinned SHA-256"));

            let dir = beside_a_program();
            let big = std::fs::File::options()
                .write(true)
                .open(file(&dir, end))
                .unwrap();
            big.set_len(MAX_BYTES + 1).unwrap();
            drop(big);
            refused(&dir, "larger than any pinned file");
        }
    }

    #[test]
    fn a_read_stops_past_the_limit() {
        let mut endless = io::repeat(0);
        let error = sha256_of(&mut endless).unwrap_err();
        assert!(error.to_string().contains("larger"), "{error}");
    }
}

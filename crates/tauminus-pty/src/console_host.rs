// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft's console host from Windows Terminal, shipped with the app and
//! used instead of the one built into Windows, which drops an OSC that arrives
//! as input (#1181). Only the files the caller's manifest pins are used,
//! checked and then held open so that none changes afterwards. Otherwise every
//! terminal opens in the built-in host.

use std::fs::File;
use std::io::{self, Read as _};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use sha2::{Digest as _, Sha256};
use tauminus_domain::console_host::{self, Found, MAX_BYTES};
use tracing::warn;

use crate::local_fs::hold_resolved_file;

/// The checked files, open for the life of the process: `OpenConsole.exe`
/// starts later, once per terminal.
static HELD: OnceLock<Vec<File>> = OnceLock::new();

/// Makes the terminals of this process use the console host in `folder`,
/// where the names `manifest` pins lie. Call it once, before the first
/// terminal opens. It reads and hashes 1.2 MB.
///
/// # Errors
/// Why the host built into Windows stays in use. The reason is logged here.
pub fn use_shipped_console_host(folder: &Path, manifest: &str) -> io::Result<()> {
    let held = checked(folder, manifest, |dll| {
        portable_pty::win::set_conpty_dll(dll).map_err(io::Error::other)
    })?;
    // `set_conpty_dll` succeeds once, so nothing is held yet.
    let _ = HELD.set(held);
    Ok(())
}

/// Checks the pinned files below `folder` and gives the library's path to
/// `load`. The files come back still held.
fn checked(
    folder: &Path,
    manifest: &str,
    load: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<Vec<File>> {
    hold_pinned(folder, manifest)
        .and_then(|(dll, held)| load(&dll).map(|()| held))
        .inspect_err(|error| warn!(%error, "terminals use the console host built into Windows"))
}

/// Opens each pinned file, denying writes and deletion, reads at most
/// [`MAX_BYTES`] of it through that handle and checks what it read. A relative
/// path or a network share is refused, as are files that do not resolve to
/// their names in one folder. The path returned is where the library's handle
/// is, without links.
fn hold_pinned(folder: &Path, manifest: &str) -> io::Result<(PathBuf, Vec<File>)> {
    let mut held = Vec::new();
    let mut found = Vec::new();
    for (_, name) in console_host::pins(manifest) {
        let path = folder.join(name);
        let named =
            |error: io::Error| io::Error::new(error.kind(), format!("{}: {error}", path.display()));
        let text = path
            .to_str()
            .ok_or_else(|| named(io::Error::other("the path is not valid Unicode")))?;
        let (mut file, real, _) = hold_resolved_file(text).map_err(named)?;
        let sha256 = sha256_of(&mut file).map_err(named)?;
        found.push(Found {
            asked: path.clone(),
            real,
            sha256,
        });
        held.push(file);
    }
    let library = console_host::check(manifest, &found)
        .map_err(|refused| io::Error::new(io::ErrorKind::InvalidData, refused.to_string()))?;
    Ok((library, held))
}

/// The SHA-256 of what `file` holds, in hex. A file larger than [`MAX_BYTES`]
/// is refused before anything of it is read.
fn sha256_of(file: &mut File) -> io::Result<String> {
    use std::fmt::Write as _;
    let larger = || io::Error::new(io::ErrorKind::InvalidData, "larger than any pinned file");
    if file.metadata()?.len() > MAX_BYTES {
        return Err(larger());
    }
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
        return Err(larger());
    }
    let mut hex = String::with_capacity(64);
    for byte in hash.finalize() {
        write!(hex, "{byte:02x}").map_err(io::Error::other)?;
    }
    Ok(hex)
}
#[cfg(test)]
pub(crate) mod tests;

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Microsoft's console host from Windows Terminal, shipped with the app and
//! used instead of the one built into Windows, which drops an OSC that arrives
//! as input (#1181). Only the files `console-host/SHA256SUMS` pins are used,
//! checked and then held open so that none changes afterwards. Otherwise every
//! terminal opens in the built-in host.

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tauminus_domain::console_host::{self, FOLDER};
use tracing::warn;

use crate::local_fs::hold_resolved_file;

/// The checked files, open for the life of the process: `OpenConsole.exe`
/// starts later, once per terminal.
static HELD: OnceLock<Vec<File>> = OnceLock::new();

/// Makes the terminals of this process use the console host in `resources`,
/// the app's resource folder. Call it once, before the first terminal opens.
/// It reads and hashes 1.2 MB.
///
/// # Errors
/// Why the host built into Windows stays in use. The reason is logged here.
pub fn use_shipped_console_host(resources: &Path) -> io::Result<()> {
    let held = checked(resources, |dll| {
        portable_pty::win::set_conpty_dll(dll).map_err(io::Error::other)
    })?;
    // `set_conpty_dll` succeeds once, so nothing is held yet.
    let _ = HELD.set(held);
    Ok(())
}

/// Checks the pinned files below `resources` and gives the library's path to
/// `load`. The files come back still held.
fn checked(resources: &Path, load: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<Vec<File>> {
    hold_pinned(resources)
        .and_then(|(dll, held)| load(&dll).map(|()| held))
        .inspect_err(|error| warn!(%error, "terminals use the console host built into Windows"))
}

/// Opens each pinned file, denying writes and deletion, and hashes what it
/// opened. A relative path or a network share is refused, as are files that do
/// not resolve to their names in one folder. The path returned is where the
/// library's handle is, without links.
fn hold_pinned(resources: &Path) -> io::Result<(PathBuf, Vec<File>)> {
    console_host::hold_pinned(
        |name| resources.join(FOLDER).join(name),
        |path| {
            let text = path
                .to_str()
                .ok_or_else(|| io::Error::other("the path is not valid Unicode"))?;
            hold_resolved_file(text).map(|(file, real, _)| (file, real))
        },
    )
}
#[cfg(test)]
pub(crate) mod tests;

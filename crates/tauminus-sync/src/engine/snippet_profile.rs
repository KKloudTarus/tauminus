// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! An older process can have a publication staged before the two libraries
//! split. A separate local base and a separate publisher are both necessary.

use super::{Doc, Inner, SyncError, target_error};
use std::fs;
use std::path::Path;

const PARTS: [(&str, &str); 4] = [
    ("doc", "doc"),
    ("staged", "staged"),
    ("projects.doc", "projects.doc"),
    ("projects.staged", "projects.staged"),
];

impl Inner {
    pub(super) fn prepare_snippet_profile(&self) -> Result<(), SyncError> {
        let Some(legacy) = self.legacy_path.as_deref() else {
            return Ok(());
        };
        if self.state_path.try_exists().map_err(|e| target_error(&e))? {
            return Ok(());
        }
        let dir = self
            .state_path
            .parent()
            .expect("the versioned sync state is in a directory");
        let mut dirs = fs::DirBuilder::new();
        dirs.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut dirs, 0o700);
        dirs.create(dir).map_err(|e| target_error(&e))?;
        let mut open = fs::OpenOptions::new();
        open.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut open, 0o600);
        let lock = open
            .open(dir.join("initialize.lock"))
            .map_err(|e| target_error(&e))?;
        lock.lock().map_err(|e| target_error(&e))?;
        if self.state_path.try_exists().map_err(|e| target_error(&e))? {
            return Ok(());
        }
        self.fork_snippet_profile(legacy)
    }

    fn fork_snippet_profile(&self, legacy: &Path) -> Result<(), SyncError> {
        let header = self.read_local(legacy, "state")?;
        let (mut state, imported) = self.decode_header(header.as_deref().map(Vec::as_slice))?;
        // The old process uses atomic replacements but cannot take our lock.
        // Recheck the files after collecting the snapshot. A changing source
        // is retried on the next sync, before any publisher can be exposed.
        let mut parts = Vec::new();
        for (extension, kind) in PARTS {
            let source = legacy.with_extension(extension);
            parts.push((
                source.clone(),
                extension,
                kind,
                if imported {
                    self.read_local(&source, kind)?
                } else {
                    None
                },
            ));
        }
        let changed = || {
            SyncError::Target(
                "the previous sync profile changed during upgrade; try sync again".into(),
            )
        };
        let mut has_base = false;
        for (source, extension, kind, bytes) in parts {
            if imported && self.read_local(&source, kind)? != bytes {
                return Err(changed());
            }
            let destination = self.state_path.with_extension(extension);
            if let Some(bytes) = bytes {
                let doc: Doc = serde_json::from_slice(&bytes)
                    .map_err(|e| SyncError::Invalid(format!("the sync state: {e}")))?;
                self.save_local(&destination, kind, &doc)?;
                if kind == "doc" {
                    has_base = true;
                    state.doc = doc;
                }
            } else {
                match fs::remove_file(destination) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(target_error(&e));
                    }
                    _ => {}
                }
            }
        }
        if self.read_local(legacy, "state")? != header {
            return Err(changed());
        }
        if imported && !has_base && state.joined {
            // A header-only backup knows the watermarks, but its missing base
            // cannot stand in for the data. Read the same objects again.
            state.reread.extend(state.seen.keys().cloned());
            state.reread.insert(state.device.clone());
        }
        // Only the final header makes the new generation usable. The old
        // writer can still finish or restart using its untouched files.
        if imported {
            self.switch_publisher(&mut state)
        } else {
            self.save_state(&mut state, None)
        }
    }
}

#[cfg(test)]
mod tests;

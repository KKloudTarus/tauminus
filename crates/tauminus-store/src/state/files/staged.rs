// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Copies remain owned by the attempt until the journal rename publishes
//! them. Failed and trimmed-out copies are removed only at the same identity.

use std::path::{Path, PathBuf};

use super::{Record, archive_proof, native_identity};

#[derive(Debug)]
struct Copy {
    path: PathBuf,
    identity: String,
    proof: Option<(usize, String)>,
    published: bool,
}

#[derive(Debug, Default)]
pub(super) struct Copies {
    entries: Vec<Copy>,
}

impl Copies {
    pub(super) fn remember(&mut self, path: &Path) -> std::io::Result<()> {
        self.entries.push(Copy {
            path: path.into(),
            identity: native_identity(path)?,
            proof: None,
            published: false,
        });
        Ok(())
    }

    pub(super) fn seal(&mut self, path: &Path, index: usize, proof: String) {
        if let Some(entry) = self.entries.iter_mut().find(|entry| entry.path == path) {
            entry.proof = Some((index, proof));
        }
    }

    pub(super) fn append(&mut self, other: &mut Self) {
        self.entries.append(&mut other.entries);
    }

    pub(super) fn published(&mut self, record: &Record) {
        for entry in &mut self.entries {
            entry.published = record
                .paths
                .iter()
                .any(|path| Path::new(path).file_name() == entry.path.file_name());
        }
    }
}

impl Drop for Copies {
    fn drop(&mut self) {
        let mut changed = false;
        let mut directory = None;
        for entry in &self.entries {
            if entry.published
                || native_identity(&entry.path).ok().as_ref() != Some(&entry.identity)
            {
                continue;
            }
            if entry.proof.as_ref().is_some_and(|(index, proof)| {
                archive_proof(&entry.path, *index).ok().as_ref() != Some(proof)
            }) {
                continue;
            }
            match std::fs::remove_file(&entry.path) {
                Ok(()) => {
                    changed = true;
                    directory = entry.path.parent();
                }
                Err(error) => {
                    tracing::warn!(?error, path = %entry.path.display(), "could not remove an unpublished recovery copy");
                }
            }
        }
        if changed && let Some(directory) = directory {
            let _ = super::sync_dir(directory);
        }
    }
}

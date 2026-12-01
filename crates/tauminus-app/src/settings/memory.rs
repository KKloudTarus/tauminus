// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! An in-memory [`SettingsStore`] with the adapter's conflict rule, for
//! tests of the book and of the IPC layer.

use std::sync::{Mutex, PoisonError};

use tauminus_domain::settings::SettingsDoc;

use super::SettingsStore;
use crate::ports::{BoxFuture, StoreError};

#[derive(Debug, Default)]
struct Held {
    file: SettingsDoc,
    /// What this store last loaded or saved.
    seen: SettingsDoc,
    saves: usize,
}

/// Holds one document. [`MemorySettingsStore::change_elsewhere`] plays
/// another window writing the file.
#[derive(Debug, Default)]
pub struct MemorySettingsStore(Mutex<Held>);

impl MemorySettingsStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Replaces the file's contents without telling this store.
    pub fn change_elsewhere(&self, doc: SettingsDoc) {
        self.held().file = doc;
    }

    /// The file's contents now.
    #[must_use]
    pub fn contents(&self) -> SettingsDoc {
        self.held().file.clone()
    }

    /// Successful saves so far.
    #[must_use]
    pub fn saves(&self) -> usize {
        self.held().saves
    }
}

impl SettingsStore for MemorySettingsStore {
    fn load(&self) -> BoxFuture<'_, Result<SettingsDoc, StoreError>> {
        let mut h = self.held();
        h.seen = h.file.clone();
        let doc = h.file.clone();
        Box::pin(async move { Ok(doc) })
    }

    fn save<'a>(&'a self, doc: &'a SettingsDoc) -> BoxFuture<'a, Result<(), StoreError>> {
        let mut h = self.held();
        let result = if h.file == h.seen {
            h.file = doc.clone();
            h.seen = doc.clone();
            h.saves += 1;
            Ok(())
        } else {
            Err(StoreError::Conflict)
        };
        Box::pin(async move { result })
    }
}

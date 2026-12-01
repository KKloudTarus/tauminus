// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The settings book: App and Host scopes over the registry (spec 22.2,
//! ADR 0042).
//!
//! A value resolves in this order: the host's override, the App value, the
//! default. A device setting resolves to this device's value or the default;
//! it has no override. Shared values live in `settings.json` behind the
//! [`SettingsStore`] port; device values live in `state.db` behind
//! [`StateStore`] and never leave the device.
//!
//! One book owns both stores' settings. Every change takes the book's lock,
//! writes to the store first, then publishes to the in-memory copy, so a
//! failed write leaves what readers see as it was. A write refused with
//! [`StoreError::Conflict`] reloads the file, as [`HostBook`](crate::HostBook)
//! does.
//!
//! Ids that this build does not define stay in the document as read and are
//! written back on every rewrite, so an older device never erases a value a
//! newer one saved.
//!
//! Complexity: a resolution costs one registry lookup (O(1), hash map) and
//! one value lookup (O(log v), v at most 512 per record, ADR 0030). A change
//! to a shared value copies the document and rewrites the file: O(v log v) in
//! the values it holds, at most 1 MiB. A device change is one `state.db` row,
//! O(log n). A group reset is O(d) in the definitions plus one file write.
//!
//! Shared state: the document and the device cache sit behind one
//! `tokio::sync::Mutex`, held across the store calls, so changes serialize
//! and no reader sees a half-applied change.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

use sha2::{Digest, Sha256};
use tauminus_domain::HostId;
use tauminus_domain::settings::{
    Definition, Registry, Scope, SettingsDoc, SettingsError, Value, ValueSource, parse_legacy,
};
use thiserror::Error;
use tokio::sync::Mutex;

use crate::ports::{BoxFuture, StoreError};
use crate::state::{StateError, StateStore};

#[cfg(any(test, feature = "testing"))]
mod memory;
#[cfg(any(test, feature = "testing"))]
pub use memory::MemorySettingsStore;

/// The `state.db` row that records which legacy webview keys were imported.
/// It is not a setting; the book skips it when it loads the device values.
const LEGACY_MARKER: &str = "_import.legacy";

/// Keeps `settings.json`, replacing everything at once as
/// [`HostStore`](crate::ports::HostStore) does.
pub trait SettingsStore: Send + Sync + 'static {
    /// An empty document when nothing was saved yet. A file at a newer
    /// version, or one that does not parse, is an error and stays as it is.
    fn load(&self) -> BoxFuture<'_, Result<SettingsDoc, StoreError>>;
    /// Writes the whole document atomically, refusing with
    /// [`StoreError::Conflict`] when the file changed since the last load or
    /// save.
    fn save<'a>(&'a self, doc: &'a SettingsDoc) -> BoxFuture<'a, Result<(), StoreError>>;
}

#[derive(Debug, Error)]
pub enum SettingsBookError {
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error(transparent)]
    State(#[from] StateError),
}

/// One setting as Settings shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingEntry {
    pub def: Definition,
    pub value: Value,
    pub source: ValueSource,
}

/// A legacy webview key and the text it held.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyEntry {
    pub key: String,
    pub value: String,
}

/// A legacy key that stays in the webview, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LegacyKept {
    pub key: String,
    pub why: String,
}

/// What an import did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LegacyReport {
    /// Keys whose value is committed and read back: the webview may delete
    /// them.
    pub delete: Vec<String>,
    /// Keys left in place and reported.
    pub kept: Vec<LegacyKept>,
}

/// What an import will do: its report so far, the document to save, and the
/// (key, setting id, value) triples to commit.
type Plan = (LegacyReport, SettingsDoc, Vec<(String, String, Value)>);

struct Inner {
    doc: SettingsDoc,
    device: HashMap<String, Value>,
}

pub struct SettingsBook {
    registry: Registry,
    shared: Arc<dyn SettingsStore>,
    state: Arc<dyn StateStore>,
    inner: Mutex<Inner>,
}

impl std::fmt::Debug for SettingsBook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsBook").finish_non_exhaustive()
    }
}

fn resolve(inner: &Inner, def: &Definition, host: Option<&HostId>) -> (Value, ValueSource) {
    let fits = |v: &&Value| def.kind.check(def.id, v).is_ok();
    if def.device {
        return match inner.device.get(def.id).filter(fits) {
            Some(v) => (v.clone(), ValueSource::Device),
            None => (def.default.value(), ValueSource::Default),
        };
    }
    if def.host
        && let Some(v) = host
            .and_then(|h| inner.doc.hosts.get(h))
            .and_then(|r| r.get(def.id))
            .filter(fits)
    {
        return (v.clone(), ValueSource::Host);
    }
    match inner.doc.app.get(def.id).filter(fits) {
        Some(v) => (v.clone(), ValueSource::App),
        None => (def.default.value(), ValueSource::Default),
    }
}

fn digest(key: &str, value: &str) -> String {
    let mut h = Sha256::new();
    h.update(key.as_bytes());
    h.update([0]);
    h.update(value.as_bytes());
    h.finalize().iter().fold(String::new(), |mut out, b| {
        let _ = write!(out, "{b:02x}");
        out
    })
}

fn read_marker(text: Option<&str>) -> BTreeMap<String, String> {
    text.unwrap_or_default()
        .lines()
        .filter_map(|l| l.split_once('\t'))
        .map(|(k, d)| (k.to_owned(), d.to_owned()))
        .collect()
}

fn write_marker(map: &BTreeMap<String, String>) -> String {
    map.iter().fold(String::new(), |mut out, (k, d)| {
        out.push_str(k);
        out.push('\t');
        out.push_str(d);
        out.push('\n');
        out
    })
}

impl SettingsBook {
    /// Loads `settings.json` and this device's values.
    ///
    /// # Errors
    /// The store's error when the file is unreadable or newer than this
    /// build; the file is left as it is.
    pub async fn open(
        registry: Registry,
        shared: Arc<dyn SettingsStore>,
        state: Arc<dyn StateStore>,
    ) -> Result<Self, SettingsBookError> {
        let doc = shared.load().await?;
        let device = Self::load_device(&registry, state.as_ref()).await?;
        Ok(Self {
            registry,
            shared,
            state,
            inner: Mutex::new(Inner { doc, device }),
        })
    }

    async fn load_device(
        registry: &Registry,
        state: &dyn StateStore,
    ) -> Result<HashMap<String, Value>, StateError> {
        let mut out = HashMap::new();
        for (id, text) in state.settings().await? {
            // A row this build cannot read keeps its place on disk and the
            // default applies.
            let Some(def) = registry.get(&id).filter(|d| d.device) else {
                continue;
            };
            if let Ok(v) = def.kind.from_plain(def.id, &text) {
                out.insert(id, v);
            }
        }
        Ok(out)
    }

    #[must_use]
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    fn def(&self, id: &str) -> Result<&Definition, SettingsError> {
        self.registry
            .get(id)
            .ok_or_else(|| SettingsError::Unknown(id.to_owned()))
    }

    /// The value of `id` for `host` (or the App scope), and where it came
    /// from. O(1) plus one value lookup.
    ///
    /// # Errors
    /// [`SettingsError::Unknown`] for an id this build does not define.
    pub async fn get(
        &self,
        id: &str,
        host: Option<&HostId>,
    ) -> Result<(Value, ValueSource), SettingsError> {
        let def = *self.def(id)?;
        let inner = self.inner.lock().await;
        Ok(resolve(&inner, &def, host))
    }

    /// Every setting with its resolved value, in definition order. O(d).
    pub async fn entries(&self, host: Option<&HostId>) -> Vec<SettingEntry> {
        let inner = self.inner.lock().await;
        self.registry
            .definitions()
            .map(|def| {
                let (value, source) = resolve(&inner, def, host);
                SettingEntry {
                    def: *def,
                    value,
                    source,
                }
            })
            .collect()
    }

    /// Saves `next` as the shared document, then publishes it. A conflict
    /// reloads the file and fails.
    async fn save_doc(
        &self,
        inner: &mut Inner,
        next: SettingsDoc,
    ) -> Result<(), SettingsBookError> {
        next.check_limits()?;
        if next == inner.doc {
            return Ok(());
        }
        match self.shared.save(&next).await {
            Ok(()) => {
                inner.doc = next;
                Ok(())
            }
            Err(StoreError::Conflict) => {
                inner.doc = self.shared.load().await?;
                Err(StoreError::Conflict.into())
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Writes `value` in `scope`: the App value, or a host's override.
    /// A write in Host scope never touches the App value.
    ///
    /// # Errors
    /// [`SettingsError`] for an unknown id, a value of the wrong type or
    /// range, or Host scope on a setting without the host flag; the store's
    /// error when the write fails.
    pub async fn write(
        &self,
        scope: &Scope,
        id: &str,
        value: Value,
    ) -> Result<(), SettingsBookError> {
        let def = *self.def(id)?;
        def.kind.check(id, &value)?;
        let mut inner = self.inner.lock().await;
        match scope {
            Scope::App if def.device => {
                self.state
                    .put_setting(id.to_owned(), value.to_plain())
                    .await?;
                inner.device.insert(id.to_owned(), value);
            }
            Scope::App => {
                let mut next = inner.doc.clone();
                next.app.insert(id.to_owned(), value);
                self.save_doc(&mut inner, next).await?;
            }
            Scope::Host(host) => {
                if !def.host {
                    return Err(SettingsError::NotPerHost(id.to_owned()).into());
                }
                let mut next = inner.doc.clone();
                next.hosts
                    .entry(host.clone())
                    .or_default()
                    .insert(id.to_owned(), value);
                self.save_doc(&mut inner, next).await?;
            }
        }
        Ok(())
    }

    /// Removes a host's override, so the host inherits the App value again.
    ///
    /// # Errors
    /// [`SettingsError`] for an unknown id or one without the host flag.
    pub async fn clear_override(&self, host: &HostId, id: &str) -> Result<(), SettingsBookError> {
        let def = *self.def(id)?;
        if !def.host {
            return Err(SettingsError::NotPerHost(id.to_owned()).into());
        }
        let mut inner = self.inner.lock().await;
        let mut next = inner.doc.clone();
        if let Some(record) = next.hosts.get_mut(host) {
            record.remove(id);
            if record.is_empty() {
                next.hosts.remove(host);
            }
        }
        self.save_doc(&mut inner, next).await
    }

    /// Resets the values of `group` in one scope and leaves other groups and
    /// the other scopes as they are. In App scope that covers the shared App
    /// values and this device's values of the group; in Host scope, that
    /// host's overrides. The shared file is written first, then the device
    /// rows; a failure between them leaves the device rows of the group set
    /// and is reported.
    ///
    /// # Errors
    /// [`SettingsError::UnknownGroup`], or the store's error.
    pub async fn reset_group(&self, scope: &Scope, group: &str) -> Result<(), SettingsBookError> {
        if !self.registry.has_group(group) {
            return Err(SettingsError::UnknownGroup(group.to_owned()).into());
        }
        let ids: Vec<&Definition> = self
            .registry
            .definitions()
            .filter(|d| d.group == group)
            .collect();
        let mut inner = self.inner.lock().await;
        let mut next = inner.doc.clone();
        match scope {
            Scope::App => {
                for def in ids.iter().filter(|d| !d.device) {
                    next.app.remove(def.id);
                }
            }
            Scope::Host(host) => {
                if let Some(record) = next.hosts.get_mut(host) {
                    for def in ids.iter().filter(|d| d.host) {
                        record.remove(def.id);
                    }
                    if record.is_empty() {
                        next.hosts.remove(host);
                    }
                }
            }
        }
        self.save_doc(&mut inner, next).await?;
        if matches!(scope, Scope::App) {
            for def in ids.iter().filter(|d| d.device) {
                if inner.device.contains_key(def.id) {
                    self.state.delete_setting(def.id.to_owned()).await?;
                    inner.device.remove(def.id);
                }
            }
        }
        Ok(())
    }

    /// Sorts the legacy entries into those to commit, those to delete and
    /// those to keep, without writing. O(k).
    fn classify_legacy(
        &self,
        inner: &Inner,
        marker: &BTreeMap<String, String>,
        entries: &[LegacyEntry],
    ) -> Result<Plan, SettingsError> {
        let mut report = LegacyReport::default();
        let mut next = inner.doc.clone();
        // Committed this run: (key, setting id, value).
        let mut commit: Vec<(String, String, Value)> = Vec::new();
        let mut seen = BTreeSet::new();
        for e in entries {
            if !seen.insert(e.key.as_str()) {
                continue;
            }
            let d = digest(&e.key, &e.value);
            if let Some(old) = marker.get(&e.key) {
                if *old == d {
                    report.delete.push(e.key.clone());
                } else {
                    report.kept.push(LegacyKept {
                        key: e.key.clone(),
                        why: "changed after it was imported; the saved value was left as it is"
                            .to_owned(),
                    });
                }
                continue;
            }
            let (id, value) = match parse_legacy(&self.registry, &e.key, &e.value) {
                Ok(p) => p,
                Err(err) => {
                    report.kept.push(LegacyKept {
                        key: e.key.clone(),
                        why: err.to_string(),
                    });
                    continue;
                }
            };
            let def = *self.def(&id)?;
            let held = if def.device {
                inner.device.get(&id)
            } else {
                inner.doc.app.get(&id)
            };
            match held {
                Some(v) if *v != value => {
                    report.kept.push(LegacyKept {
                        key: e.key.clone(),
                        why: format!("{id} already holds a different value"),
                    });
                    continue;
                }
                None if !def.device => {
                    next.app.insert(id.clone(), value.clone());
                }
                Some(_) | None => {}
            }
            commit.push((e.key.clone(), id, value));
        }
        Ok((report, next, commit))
    }

    /// Imports the webview's legacy keys (ADR 0042).
    ///
    /// The marker row in `state.db` holds a digest of each imported key's
    /// text. A key is imported once: a value that the stores already hold is
    /// never overwritten, so a value the user set in the new Settings
    /// survives a repeated import. Commit order is the shared file, the
    /// device rows, then the marker, so a stop before the marker repeats the
    /// whole import harmlessly. `delete` lists a key only after the
    /// stores were read back and hold its value, or when the marker already
    /// holds the digest of exactly this text. A key whose text differs from
    /// the marker's digest was changed after the import: it is kept and
    /// reported, never overwritten and never deleted.
    ///
    /// Cost: O(k) for k entries, one file write and at most k row writes.
    ///
    /// # Errors
    /// The store's error; nothing is deleted then.
    pub async fn import_legacy(
        &self,
        entries: &[LegacyEntry],
    ) -> Result<LegacyReport, SettingsBookError> {
        let mut inner = self.inner.lock().await;
        let mut marker = read_marker(
            self.state
                .setting(LEGACY_MARKER.to_owned())
                .await?
                .as_deref(),
        );
        let (mut report, next, commit) = self.classify_legacy(&inner, &marker, entries)?;
        self.save_doc(&mut inner, next).await?;
        for (_, id, value) in &commit {
            let def = self.def(id)?;
            if def.device && !inner.device.contains_key(id) {
                self.state.put_setting(id.clone(), value.to_plain()).await?;
                inner.device.insert(id.clone(), value.clone());
            }
        }
        if !commit.is_empty() {
            for e in entries {
                if commit.iter().any(|(k, _, _)| *k == e.key) {
                    marker.insert(e.key.clone(), digest(&e.key, &e.value));
                }
            }
            self.state
                .put_setting(LEGACY_MARKER.to_owned(), write_marker(&marker))
                .await?;
        }
        // Read back from the stores, not from the copies in memory.
        let stored = self.shared.load().await?;
        let stored_marker = read_marker(
            self.state
                .setting(LEGACY_MARKER.to_owned())
                .await?
                .as_deref(),
        );
        for (key, id, value) in commit {
            let def = *self.def(&id)?;
            let back = if def.device {
                match self.state.setting(id.clone()).await? {
                    Some(t) => def.kind.from_plain(&id, &t).ok(),
                    None => None,
                }
            } else {
                stored.app.get(&id).cloned()
            };
            let digest_ok = entries
                .iter()
                .find(|e| e.key == key)
                .is_some_and(|e| stored_marker.get(&key) == Some(&digest(&e.key, &e.value)));
            if back.as_ref() == Some(&value) && digest_ok {
                report.delete.push(key);
            } else {
                report.kept.push(LegacyKept {
                    key,
                    why: "the stored value did not read back".to_owned(),
                });
            }
        }
        inner.doc = stored;
        report.delete.sort();
        Ok(report)
    }
}

#[cfg(test)]
mod tests;

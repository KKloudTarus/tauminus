// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! A versioned settings part alongside the legacy hosts and snippets document.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use tauminus_domain::settings::{Registry, SettingsDoc, SyncRule};

use super::projects::{Metadata, Prepared};
use super::{
    Doc, Flat, Inner, JoinInput, Read, State, SyncData, SyncError, interchange, join_docs, short,
};

pub(super) fn is_record(key: &str) -> bool {
    key == "setting:app"
        || key
            .strip_prefix("setting:host/")
            .is_some_and(|host| tauminus_domain::HostId::parse(host).is_ok())
}

fn shared(registry: &Registry, id: &str) -> bool {
    registry
        .get(id)
        .is_none_or(|def| def.sync != SyncRule::Local)
}

// The disk adapter preserves the original spelling of opaque JSON, including
// duplicate object members. Keep its raw text through the CRDT too.
#[derive(Serialize, Deserialize)]
struct RawSettings {
    version: u32,
    app: BTreeMap<String, Box<RawValue>>,
    hosts: BTreeMap<String, BTreeMap<String, Box<RawValue>>>,
}

fn flat(local: &SettingsDoc, registry: &Registry) -> Result<Flat, String> {
    let bytes = interchange::settings_to_json(local)?;
    let file: RawSettings = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let mut flat = Flat::new();
    let mut add = |key, fields: BTreeMap<String, Box<RawValue>>| {
        let record = flat.entry(key).or_default();
        for (id, value) in fields {
            if shared(registry, &id) {
                // A JSON string holding the raw bytes also distinguishes an
                // opaque JSON null from the CRDT's field-deletion marker.
                record.insert(id, Value::String(value.get().to_owned()));
            }
        }
    };
    add("setting:app".to_owned(), file.app);
    for (host, record) in file.hosts {
        add(format!("setting:host/{host}"), record);
    }
    Ok(flat)
}

fn project(doc: &Doc, local: &SettingsDoc, registry: &Registry) -> Result<SettingsDoc, String> {
    let mut file = RawSettings {
        version: interchange::SETTINGS_VERSION,
        app: BTreeMap::new(),
        hosts: BTreeMap::new(),
    };
    for (key, record) in &doc.records {
        if !record.alive() {
            continue;
        }
        let mut values = BTreeMap::new();
        for (id, cell) in &record.fields {
            if cell.value.is_null() || !shared(registry, id) {
                continue;
            }
            let raw = if let Some(raw) = cell.value.as_str() {
                raw.to_owned()
            } else if let Some([value]) = cell.value.as_array().map(Vec::as_slice) {
                // Settings snapshots written before raw JSON was preserved.
                value.to_string()
            } else {
                return Err("invalid settings field".to_owned());
            };
            values.insert(
                id.clone(),
                RawValue::from_string(raw).map_err(|e| e.to_string())?,
            );
        }
        if key == "setting:app" {
            file.app = values;
        } else if let Some(host) = key.strip_prefix("setting:host/") {
            file.hosts.insert(host.to_owned(), values);
        }
    }
    let bytes = serde_json::to_vec(&file).map_err(|e| e.to_string())?;
    let mut next = interchange::settings_from_json(&bytes)?;
    // Some device-local settings also allow a host override in the shared file.
    next.app.extend(
        local
            .app
            .iter()
            .filter(|(k, _)| !shared(registry, k))
            .map(|(k, v)| (k.clone(), v.clone())),
    );
    for (host, values) in &local.hosts {
        for (k, v) in values.iter().filter(|(k, _)| !shared(registry, k)) {
            next.hosts
                .entry(host.clone())
                .or_default()
                .insert(k.clone(), v.clone());
        }
    }
    interchange::settings_to_json(&next)?;
    Ok(next)
}

impl Read {
    pub(super) fn merge_settings(&mut self, device: &str, part: Option<Value>) {
        let Some(mut part) = part else {
            return;
        };
        if part.get("version").and_then(Value::as_u64)
            > Some(u64::from(interchange::SETTINGS_VERSION))
        {
            if self.newer_settings.insert(device.to_owned()) {
                self.notices.push(format!(
                    "device {} uses a newer settings format; update Tauminus to sync its settings",
                    short(device)
                ));
            }
            return;
        }
        if part.get("version").and_then(Value::as_u64)
            != Some(u64::from(interchange::SETTINGS_VERSION))
        {
            self.notices.push(format!(
                "device {} sent an unreadable settings document",
                short(device)
            ));
            return;
        }
        let Ok(mut doc) = serde_json::from_value::<Doc>(
            part.as_object_mut()
                .and_then(|value| value.remove("doc"))
                .unwrap_or_default(),
        ) else {
            self.notices.push(format!(
                "device {} sent an unreadable settings document",
                short(device)
            ));
            return;
        };
        let registry = Registry::builtin();
        doc.records.retain(|key, _| is_record(key));
        for record in doc.records.values_mut() {
            record.fields.retain(|id, _| shared(&registry, id));
        }
        if project(&doc, &SettingsDoc::default(), &registry).is_err() {
            self.notices.push(format!(
                "device {} sent invalid settings or exceeded the settings limit",
                short(device)
            ));
            return;
        }
        self.settings.merge(&doc);
        self.settings_sources.insert(device.to_owned());
    }
}

impl Inner {
    pub(super) fn settings_path(&self, kind: &str) -> PathBuf {
        self.state_path.with_extension(format!("settings.{kind}"))
    }

    pub(super) fn prepare_settings(
        &self,
        state: &mut State,
        read: &mut Read,
        local: &mut SyncData,
        first: bool,
        now: u64,
    ) -> Result<Prepared, SyncError> {
        let mut result = Prepared {
            doc: None,
            edited: local.settings.is_some()
                && !state.settings_sync.enabled
                && !state.settings.records.is_empty(),
            notices: Vec::new(),
            clashes: Vec::new(),
            metadata: Metadata {
                enabled: local.settings.is_some(),
                newer: std::mem::take(&mut read.newer_settings),
                retry: BTreeSet::new(),
            },
        };
        let Some(settings) = &mut local.settings else {
            return Ok(result);
        };
        let path = self.settings_path("staged");
        let staged = self.load_doc(&path, "settings.staged")?;
        let registry = Registry::builtin();
        let mut fields = flat(settings, &registry).map_err(SyncError::Invalid)?;
        if first {
            // With no adopted settings base, a missing local field has never
            // been reset here. Do not turn its absence into a competing edit.
            for (key, peer) in &read.settings.records {
                if let Some(here) = fields.get_mut(key) {
                    for (id, cell) in &peer.fields {
                        here.entry(id.clone()).or_insert_with(|| cell.value.clone());
                    }
                }
            }
        }
        // An empty override map means all its fields were reset. The same host
        // can gain overrides again, so keep the record and tombstone its fields.
        for key in state.settings.records.keys() {
            fields.entry(key.clone()).or_default();
        }
        let mut clock = state.clock.clone();
        let (doc, clashes, edited) = join_docs(
            JoinInput {
                ancestor: None,
                base: &state.settings,
                theirs: &read.settings,
                flat: &fields,
                staged: staged.as_ref(),
                first,
            },
            &state.device,
            &mut clock,
            now,
            &mut result.notices,
        );
        result.metadata.retry.extend(
            state
                .settings_sync
                .retry
                .iter()
                .filter(|device| read.seen.contains_key(*device) && !read.from.contains(*device))
                .cloned(),
        );
        match project(&doc, settings, &registry) {
            Ok(next) => {
                if doc != state.settings || path.is_file() {
                    self.save_local(&path, "settings.staged", &doc)?;
                }
                state.clock = clock;
                *settings = next;
                for (record, value) in &doc.records {
                    for (id, cell) in &value.fields {
                        local
                            .setting_devices
                            .insert((record.clone(), id.clone()), cell.at.device.clone());
                    }
                }
                if clashes
                    .iter()
                    .chain(&read.told)
                    .any(|c| is_record(&c.record))
                {
                    let peer = project(&read.settings, &SettingsDoc::default(), &registry)
                        .map_err(SyncError::Invalid)?;
                    for clash in clashes
                        .iter()
                        .chain(&read.told)
                        .filter(|c| is_record(&c.record))
                    {
                        let Some(cell) = read
                            .settings
                            .records
                            .get(&clash.record)
                            .and_then(|r| r.fields.get(&clash.field))
                        else {
                            continue;
                        };
                        let record = if clash.record == "setting:app" {
                            Some(&peer.app)
                        } else {
                            clash
                                .record
                                .strip_prefix("setting:host/")
                                .and_then(|host| tauminus_domain::HostId::parse(host).ok())
                                .and_then(|host| peer.hosts.get(&host))
                        };
                        let value = record.and_then(|r| r.get(&clash.field)).cloned();
                        local.setting_alternatives.insert(
                            (clash.record.clone(), clash.field.clone()),
                            (value, cell.at.device.clone()),
                        );
                    }
                }
                result.edited |= edited;
                result.clashes = clashes;
                result.doc = Some(doc);
            }
            Err(why) => {
                result
                    .notices
                    .push(format!("settings could not be synced: {why}"));
                result.metadata.retry.append(&mut read.settings_sources);
            }
        }
        Ok(result)
    }
}

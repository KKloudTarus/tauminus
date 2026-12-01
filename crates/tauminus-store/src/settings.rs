// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The `settings.json` format, version 1 (ADR 0042), and its store.
//!
//! ```json
//! { "version": 1,
//!   "app":   { "appearance.theme": "dark" },
//!   "hosts": { "<host id>": { "terminal.bell": true } } }
//! ```
//!
//! Structure is strict: an unknown top-level field, a missing version or a
//! host id that is not an id is an error, as in `hosts.json`. Setting ids are
//! open: an id this build does not define is kept with its value and written
//! back, so an older device never erases a newer one's setting. A value that
//! is a boolean, an integer or a string is read as such; any other JSON value
//! (null, a float, an array, an object) is carried as its JSON text and
//! written back as the same JSON value. Object keys of such a value come back
//! in sorted order.
//!
//! A file at another version, or one that does not parse, is refused in
//! place: [`JsonSettingsStore`] reports it from `load` and from every later
//! `save`, and writes nothing.
//!
//! Caps (ADR 0030): 1 MiB per file, 512 values per record, 128-byte ids,
//! 16 KiB per value. Reading or writing costs O(v) in the values.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize, ser::Error as _};
use serde_json::Value as Json;
use tauminus_app::ports::{BoxFuture, StoreError};
use tauminus_app::settings::SettingsStore;
use tauminus_domain::HostId;
use tauminus_domain::settings::{MAX_FILE_BYTES, SettingsDoc, Value};

use crate::JsonFile;

pub(crate) const VERSION: u32 = 1;

/// Only the version, read first so a newer file is named as such even when
/// it has fields this build does not know.
#[derive(Deserialize)]
struct Head {
    version: u32,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    version: u32,
    #[serde(default)]
    app: BTreeMap<String, Json>,
    #[serde(default)]
    hosts: BTreeMap<String, BTreeMap<String, Json>>,
}

fn from_json_value(v: &Json) -> Value {
    match v {
        Json::Bool(b) => Value::Bool(*b),
        Json::Number(n) => n
            .as_i64()
            .map_or_else(|| Value::Opaque(v.to_string()), Value::Int),
        Json::String(s) => Value::Text(s.clone()),
        _ => Value::Opaque(v.to_string()),
    }
}

fn to_json_value(v: &Value) -> Result<Json, serde_json::Error> {
    Ok(match v {
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::from(*i),
        Value::Text(t) => Json::String(t.clone()),
        Value::Opaque(t) => serde_json::from_str(t)?,
    })
}

fn record(r: BTreeMap<String, Json>) -> BTreeMap<String, Value> {
    r.into_iter()
        .map(|(k, v)| (k, from_json_value(&v)))
        .collect()
}

fn record_json(r: &BTreeMap<String, Value>) -> Result<BTreeMap<String, Json>, serde_json::Error> {
    r.iter()
        .map(|(k, v)| Ok((k.clone(), to_json_value(v)?)))
        .collect()
}

/// O(v).
pub(crate) fn to_json(doc: &SettingsDoc) -> Result<Vec<u8>, serde_json::Error> {
    doc.check_limits().map_err(serde_json::Error::custom)?;
    let file = File {
        version: VERSION,
        app: record_json(&doc.app)?,
        hosts: doc
            .hosts
            .iter()
            .map(|(h, r)| Ok((h.to_string(), record_json(r)?)))
            .collect::<Result<_, serde_json::Error>>()?,
    };
    let mut bytes = serde_json::to_vec_pretty(&file)?;
    bytes.push(b'\n');
    if bytes.len() > MAX_FILE_BYTES {
        return Err(serde_json::Error::custom(format!(
            "the settings file would take {} bytes; the limit is {MAX_FILE_BYTES}",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// Checks the version, the structure and the caps. O(v).
pub(crate) fn from_json(bytes: &[u8]) -> Result<SettingsDoc, String> {
    if bytes.len() > MAX_FILE_BYTES {
        return Err(format!(
            "it is {} bytes, over the limit of {MAX_FILE_BYTES}",
            bytes.len()
        ));
    }
    let head: Head = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    if head.version != VERSION {
        return Err(format!(
            "it is version {}, and this build reads version {VERSION}; update Tauminus",
            head.version
        ));
    }
    let file: File = serde_json::from_slice(bytes).map_err(|e| e.to_string())?;
    let hosts = file
        .hosts
        .into_iter()
        .map(|(h, r)| {
            let id = HostId::parse(&h).map_err(|e| e.to_string())?;
            Ok((id, record(r)))
        })
        .collect::<Result<_, String>>()?;
    let doc = SettingsDoc {
        app: record(file.app),
        hosts,
    };
    doc.check_limits().map_err(|e| e.to_string())?;
    Ok(doc)
}

/// Settings kept in `path`, usually `settings.json` in the app's config
/// directory. The write is atomic and refused when the file changed since
/// this store last read it, as for `hosts.json`.
#[derive(Debug, Clone)]
pub struct JsonSettingsStore {
    file: JsonFile,
    /// Why the last load refused the file; saves refuse with it too.
    refused: Arc<Mutex<Option<String>>>,
}

impl JsonSettingsStore {
    pub fn new(path: PathBuf) -> Self {
        Self {
            file: JsonFile::new(path, "settings file"),
            refused: Arc::default(),
        }
    }
}

impl SettingsStore for JsonSettingsStore {
    fn load(&self) -> BoxFuture<'_, Result<SettingsDoc, StoreError>> {
        Box::pin(async move {
            let loaded = self.file.load(SettingsDoc::default, from_json).await;
            *self.refused.lock().unwrap_or_else(PoisonError::into_inner) = match &loaded {
                Err(StoreError::Corrupt(why)) => Some(why.clone()),
                _ => None,
            };
            loaded
        })
    }

    fn save<'a>(&'a self, doc: &'a SettingsDoc) -> BoxFuture<'a, Result<(), StoreError>> {
        let bytes = to_json(doc);
        Box::pin(async move {
            let refused = self
                .refused
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(why) = refused {
                return Err(StoreError::Corrupt(why));
            }
            self.file.save(bytes).await
        })
    }
}

#[cfg(test)]
mod tests;

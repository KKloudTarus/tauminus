// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::fs::{self, File};
use std::io::{Read as _, Write as _};
use std::path::{Path, PathBuf};

use super::{AddedEntry, ConfigEntry, EntryError};
use serde::{Deserialize, Serialize};
use tauminus_domain::agent_launch::AgentCli;
use tauminus_domain::{HostId, HostRef};

#[derive(Debug, Clone)]
pub(super) struct Registry(PathBuf);

#[derive(Debug)]
pub struct Receipt {
    pub id: String,
    pub added: AddedEntry,
    pub(super) binding: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    host: Option<String>,
    binding: Option<String>,
    cli: String,
    file: String,
    line: String,
    at_ms: u64,
}

fn error(e: impl std::fmt::Display) -> EntryError {
    EntryError::Receipt(e.to_string())
}
fn receipt_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl Registry {
    pub(super) fn new(path: PathBuf) -> Self {
        Self(path)
    }
    fn lock(&self) -> Result<File, EntryError> {
        fs::create_dir_all(&self.0).map_err(error)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(self.0.join("registry.lock"))
            .map_err(error)?;
        lock.try_lock().map_err(error)?;
        Ok(lock)
    }
    fn read(path: &Path, id: &str) -> Result<Receipt, EntryError> {
        let file = File::open(path).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                EntryError::Unknown
            } else {
                error(e)
            }
        })?;
        if file.metadata().map_err(error)?.len() > 64 * 1024 {
            return Err(error("oversize receipt"));
        }
        let r: Record = serde_json::from_reader(file.take(64 * 1024)).map_err(error)?;
        let host = match r.host {
            Some(s) => HostRef::Saved(HostId::parse(&s).map_err(error)?),
            None => HostRef::Local,
        };
        let cli = AgentCli::ALL
            .into_iter()
            .find(|cli| cli.id() == r.cli)
            .ok_or_else(|| error("unknown agent"))?;
        let entry = ConfigEntry {
            cli,
            file: r.file,
            line: r.line,
        };
        super::check(&entry)?;
        Ok(Receipt {
            id: id.to_owned(),
            binding: r.binding,
            added: AddedEntry {
                host,
                entry,
                consented_at_ms: r.at_ms,
            },
        })
    }
    pub(super) fn list(&self, host: &HostRef) -> Result<Vec<Receipt>, EntryError> {
        let files = match fs::read_dir(&self.0) {
            Ok(files) => files,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(e) => return Err(error(e)),
        };
        let mut rows = Vec::new();
        for file in files {
            let path = file.map_err(error)?.path();
            if path.extension().is_none_or(|e| e != "json") {
                continue;
            }
            let id = path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|s| receipt_id(s))
                .ok_or_else(|| error("invalid receipt name"))?;
            let row = match Self::read(&path, id) {
                Err(EntryError::Unknown) => continue,
                result => result?,
            };
            if row.added.host == *host {
                rows.push(row);
            }
        }
        rows.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(rows)
    }
    pub(super) fn reserve(
        &self,
        host: &HostRef,
        entry: &ConfigEntry,
        at_ms: u64,
        binding: Option<&str>,
    ) -> Result<Pending, EntryError> {
        let lock = self.lock()?;
        let id = format!("{:032x}", rand::random::<u128>());
        let final_path = self.0.join(format!("{id}.json"));
        let path = final_path.with_extension("pending");
        let record = Record {
            host: match host {
                HostRef::Local => None,
                HostRef::Saved(id) => Some(id.to_string()),
            },
            binding: binding.map(str::to_owned),
            cli: entry.cli.id().into(),
            file: entry.file.clone(),
            line: entry.line.clone(),
            at_ms,
        };
        let mut options = File::options();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path).map_err(error)?;
        let pending = Pending {
            path,
            final_path,
            _lock: lock,
        };
        file.write_all(&serde_json::to_vec(&record).map_err(error)?)
            .map_err(error)?;
        file.sync_all().map_err(error)?;
        Ok(pending)
    }
    pub(super) fn claim(&self, host: &HostRef, id: &str) -> Result<Claim, EntryError> {
        if !receipt_id(id) {
            return Err(EntryError::Unknown);
        }
        let lock = self.lock()?;
        let path = self.0.join(format!("{id}.json"));
        let receipt = Self::read(&path, id)?;
        if receipt.added.host != *host {
            return Err(EntryError::Unknown);
        }
        Ok(Claim {
            path,
            receipt,
            _lock: lock,
        })
    }
}
pub(super) struct Pending {
    path: PathBuf,
    final_path: PathBuf,
    _lock: File,
}
impl Pending {
    pub(super) fn commit(self) -> Result<(), EntryError> {
        fs::rename(&self.path, &self.final_path).map_err(error)?;
        sync_parent(&self.final_path)
    }
}
impl Drop for Pending {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}
pub(super) struct Claim {
    path: PathBuf,
    pub receipt: Receipt,
    _lock: File,
}
impl Claim {
    pub(super) fn retire(self) -> Result<(), EntryError> {
        fs::remove_file(&self.path).map_err(error)?;
        sync_parent(&self.path)
    }
}
fn sync_parent(path: &Path) -> Result<(), EntryError> {
    #[cfg(unix)]
    File::open(path.parent().expect("receipt directory"))
        .and_then(|f| f.sync_all())
        .map_err(error)?;
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

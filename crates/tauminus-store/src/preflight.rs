// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Versioned device-only inventory in the existing state.db inventory table.
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tauminus_app::ports::BoxFuture;
use tauminus_app::preflight::InventoryStore;
use tauminus_app::state::{InventoryCacheRecord, StateError, StateStore};
use tauminus_domain::{
    HostRef,
    preflight::{CheckStatus, Discovery, HostInventory, ProbeResult, SignIn},
};

pub struct StateInventory {
    state: Arc<dyn StateStore>,
}
impl StateInventory {
    pub fn new(state: Arc<dyn StateStore>) -> Self {
        Self { state }
    }
}
fn key(host: &HostRef) -> String {
    match host {
        HostRef::Local => "local".to_owned(),
        HostRef::Saved(id) => format!("ssh:{}", id.as_str()),
    }
}
#[derive(Serialize, Deserialize)]
struct Document {
    version: u32,
    default_shell: Option<String>,
    #[serde(default)]
    host_binding: Option<String>,
    probes: Vec<Probe>,
}
#[derive(Serialize, Deserialize)]
struct Probe {
    group: String,
    status: String,
    reason: Option<String>,
    checked_ms: i64,
    #[serde(default)]
    observed_ms: Option<i64>,
    data: Vec<Fact>,
}
#[derive(Serialize, Deserialize)]
struct Fact {
    name: String,
    path: String,
    version: Option<String>,
    signed_in: String,
    login: bool,
    args: Vec<String>,
}

fn invalid() -> StateError {
    StateError::Corrupt("invalid or newer preflight inventory".to_owned())
}
fn encode(inventory: &HostInventory) -> Result<String, StateError> {
    let document = Document {
        version: 1,
        default_shell: inventory.default_shell.clone(),
        host_binding: inventory.host_binding.clone(),
        probes: inventory
            .probes
            .iter()
            .map(|p| Probe {
                group: p.group.clone(),
                status: match p.status {
                    CheckStatus::Found => "found",
                    CheckStatus::NotFound => "notFound",
                    CheckStatus::Unsupported => "unsupported",
                    CheckStatus::Failed => "failed",
                }
                .to_owned(),
                reason: p.reason.clone(),
                checked_ms: p.checked_ms,
                observed_ms: p.observed_ms,
                data: p
                    .data
                    .iter()
                    .map(|d| Fact {
                        name: d.name.clone(),
                        path: d.path.clone(),
                        version: d.version.clone(),
                        signed_in: match d.signed_in {
                            SignIn::Unknown => "unknown",
                            SignIn::SignedIn => "yes",
                            SignIn::SignedOut => "no",
                        }
                        .to_owned(),
                        login: d.login,
                        args: d.args.clone(),
                    })
                    .collect(),
            })
            .collect(),
    };
    serde_json::to_string(&document).map_err(|_| invalid())
}
fn decode(payload: &str) -> Result<HostInventory, StateError> {
    let document: Document = serde_json::from_str(payload).map_err(|_| invalid())?;
    if document.version != 1 || document.probes.len() > 8 {
        return Err(invalid());
    }
    let mut probes = Vec::new();
    for p in document.probes {
        if p.data.len() > tauminus_app::preflight::MAX_RECORDS
            || probes.iter().any(|old: &ProbeResult| old.group == p.group)
        {
            return Err(invalid());
        }
        let status = match p.status.as_str() {
            "found" => CheckStatus::Found,
            "notFound" => CheckStatus::NotFound,
            "unsupported" => CheckStatus::Unsupported,
            "failed" => CheckStatus::Failed,
            _ => return Err(invalid()),
        };
        let mut data = Vec::new();
        for d in p.data {
            let signed_in = match d.signed_in.as_str() {
                "unknown" => SignIn::Unknown,
                "yes" => SignIn::SignedIn,
                "no" => SignIn::SignedOut,
                _ => return Err(invalid()),
            };
            data.push(Discovery {
                name: d.name,
                path: d.path,
                version: d.version,
                signed_in,
                login: d.login,
                args: d.args,
            });
        }
        probes.push(ProbeResult {
            group: p.group,
            status,
            reason: p.reason,
            checked_ms: p.checked_ms,
            observed_ms: p.observed_ms,
            data,
        });
    }
    Ok(HostInventory {
        probes,
        default_shell: document.default_shell,
        host_binding: document.host_binding,
    })
}
impl InventoryStore for StateInventory {
    fn get<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Result<HostInventory, StateError>> {
        Box::pin(async move {
            match self.state.inventory(key(host)).await? {
                Some(row) => decode(&row.payload),
                None => Ok(HostInventory::default()),
            }
        })
    }
    fn put<'a>(
        &'a self,
        host: &'a HostRef,
        inventory: &'a HostInventory,
        checked_ms: i64,
    ) -> BoxFuture<'a, Result<(), StateError>> {
        Box::pin(async move {
            self.state
                .put_inventory(
                    key(host),
                    InventoryCacheRecord {
                        payload: encode(inventory)?,
                        fetched_ms: checked_ms,
                    },
                )
                .await
        })
    }
}

impl std::fmt::Debug for StateInventory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StateInventory").finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn persists_per_host_and_refuses_newer_data() {
        let state = Arc::new(tauminus_app::state::MemoryStateStore::default());
        let store = StateInventory::new(state.clone());
        let inventory = HostInventory {
            probes: vec![ProbeResult {
                group: "shells".into(),
                status: CheckStatus::Found,
                reason: None,
                checked_ms: 42,
                observed_ms: Some(42),
                data: vec![Discovery {
                    name: "fish".into(),
                    path: "/bin/fish".into(),
                    version: Some("fish 4".into()),
                    signed_in: SignIn::Unknown,
                    login: true,
                    args: vec!["-l".into()],
                }],
            }],
            default_shell: Some("/bin/fish".into()),
            host_binding: None,
        };
        store.put(&HostRef::Local, &inventory, 42).await.unwrap();
        assert_eq!(store.get(&HostRef::Local).await.unwrap(), inventory);
        let other = HostRef::Saved(tauminus_domain::HostId::parse("another").unwrap());
        assert_eq!(store.get(&other).await.unwrap(), HostInventory::default());
        state
            .put_inventory(
                key(&other),
                InventoryCacheRecord {
                    payload: "{\"version\":2,\"default_shell\":null,\"probes\":[]}".into(),
                    fetched_ms: 43,
                },
            )
            .await
            .unwrap();
        assert!(store.get(&other).await.is_err());
    }
}

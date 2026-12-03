// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One inventory for all host consumers; no raw execution command is exposed to IPC.
use crate::ipc::{CommandError, ErrorCode};
use serde::Serialize;
use specta::Type;
use std::sync::Arc;
use tauminus_app::{ports::HostFolders, preflight::Preflight};
use tauminus_domain::{
    HostId, HostRef,
    preflight::{CheckStatus, HostInventory, SignIn},
};
use tauri::State;

pub(crate) struct PreflightState(
    pub(crate) Option<(Arc<Preflight>, Arc<dyn HostFolders>)>,
    pub(crate) Option<Arc<tauminus_app::SshHosts>>,
);
impl PreflightState {
    pub(crate) fn ready(&self) -> Result<&(Arc<Preflight>, Arc<dyn HostFolders>), CommandError> {
        self.0.as_ref().ok_or_else(|| {
            CommandError::new(ErrorCode::StoreFailed, "host inventory is unavailable")
        })
    }
}
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InventoryView {
    probes: Vec<ProbeView>,
    default_shell: Option<String>,
    tmux_control: CapabilityView,
    herdr_background_sessions: CapabilityView,
}
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct ProbeView {
    group: String,
    status: String,
    reason: Option<String>,
    checked_ms: f64,
    observed_ms: Option<f64>,
    data: Vec<DiscoveryView>,
}
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct DiscoveryView {
    name: String,
    path: String,
    version: Option<String>,
    signed_in: String,
    login: bool,
    args: Vec<String>,
}
#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
struct CapabilityView {
    enabled: bool,
    needs_update: bool,
    reason: Option<String>,
}
impl From<tauminus_domain::preflight::Capability> for CapabilityView {
    fn from(capability: tauminus_domain::preflight::Capability) -> Self {
        Self {
            enabled: capability.enabled,
            needs_update: capability.needs_update,
            reason: capability.reason,
        }
    }
}
impl From<HostInventory> for InventoryView {
    fn from(inventory: HostInventory) -> Self {
        Self {
            tmux_control: inventory.tmux_control().into(),
            herdr_background_sessions: inventory.herdr_background_sessions().into(),
            default_shell: inventory.default_shell,
            probes: inventory
                .probes
                .into_iter()
                .map(|p| ProbeView {
                    group: p.group,
                    status: match p.status {
                        CheckStatus::Found => "found",
                        CheckStatus::NotFound => "notFound",
                        CheckStatus::Unsupported => "unsupported",
                        CheckStatus::Failed => "failed",
                    }
                    .into(),
                    reason: p.reason,
                    checked_ms: timestamp(p.checked_ms),
                    observed_ms: p.observed_ms.map(timestamp),
                    data: p
                        .data
                        .into_iter()
                        .map(|d| DiscoveryView {
                            name: d.name,
                            path: d.path,
                            version: d.version,
                            signed_in: match d.signed_in {
                                SignIn::Unknown => "unknown",
                                SignIn::SignedIn => "signedIn",
                                SignIn::SignedOut => "signedOut",
                            }
                            .into(),
                            login: d.login,
                            args: d.args,
                        })
                        .collect(),
                })
                .collect(),
        }
    }
}
#[expect(
    clippy::cast_precision_loss,
    reason = "Unix milliseconds fit JavaScript Date's numeric representation"
)]
fn timestamp(value: i64) -> f64 {
    value as f64
}

fn host(id: Option<String>) -> Result<HostRef, CommandError> {
    id.map_or(Ok(HostRef::Local), |id| {
        HostId::parse(&id)
            .map(HostRef::Saved)
            .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))
    })
}
fn error(e: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::StoreFailed, e.to_string())
}
fn now() -> i64 {
    use tauminus_app::ports::Clock;
    i64::try_from(tauminus_app::ports::SystemClock.unix_ms()).unwrap_or(i64::MAX)
}
#[tauri::command]
#[specta::specta]
pub(crate) async fn inventory_get(
    state: State<'_, PreflightState>,
    host_id: Option<String>,
) -> Result<InventoryView, CommandError> {
    state
        .ready()?
        .0
        .inventory_get(&host(host_id)?)
        .await
        .map(Into::into)
        .map_err(error)
}
#[tauri::command]
#[specta::specta]
pub(crate) async fn preflight_run(
    state: State<'_, PreflightState>,
    host_id: Option<String>,
) -> Result<InventoryView, CommandError> {
    let (preflight, folders) = state.ready()?;
    let host = host(host_id)?;
    // Only this explicit command may acquire a no-prompt foreground lease.
    let lease = if matches!(host, HostRef::Saved(_)) {
        let access = state
            .1
            .as_ref()
            .ok_or_else(|| error("SSH access unavailable"))?;
        match access.preflight_lease(&host).await {
            Ok(lease) => Some(lease),
            Err(reason) => {
                return preflight
                    .failed(&host, &reason, now())
                    .await
                    .map(Into::into)
                    .map_err(error);
            }
        }
    } else {
        None
    };
    let result = if let Some(lease) = lease {
        preflight
            .run_with(
                &host,
                lease.family,
                now(),
                Some(lease.binding.clone()),
                &lease,
            )
            .await
    } else {
        match folders.family_live(&host).await {
            Ok(family) => preflight.run_bound(&host, family, now(), None).await,
            Err(reason) => preflight.failed(&host, &reason.to_string(), now()).await,
        }
    };
    result.map(Into::into).map_err(error)
}
#[tauri::command]
#[specta::specta]
pub(crate) async fn host_default_shell_set(
    state: State<'_, PreflightState>,
    host_id: Option<String>,
    path: String,
) -> Result<InventoryView, CommandError> {
    state
        .ready()?
        .0
        .set_default_shell(&host(host_id)?, &path, now())
        .await
        .map(Into::into)
        .map_err(error)
}

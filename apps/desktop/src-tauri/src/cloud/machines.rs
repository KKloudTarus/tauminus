// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! EC2 desktop lifecycle. A reservation is durable before the first paid request.

mod state;
#[cfg(test)]
mod tests;
mod trust;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_cloud::Clis;
use tauminus_cloud::machines::{Ec2CreateError, Ec2Launch, Ec2Machine, Ec2Scope};
use tauri::State;

use crate::ipc::{CommandError, ErrorCode};
use crate::projects::ProjectsState;
use state::Book;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CloudMachineScope {
    profile: String,
    account: String,
    region: String,
}

impl From<&CloudMachineScope> for Ec2Scope {
    fn from(s: &CloudMachineScope) -> Self {
        Self {
            profile: s.profile.clone(),
            account: s.account.clone(),
            region: s.region.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CloudMachineAsk {
    scope: CloudMachineScope,
    worktree: String,
    image_id: String,
    instance_type: String,
    subnet_id: String,
    security_group_id: String,
    key_name: String,
    ttl_hours: u8,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct CloudMachineView {
    scope: CloudMachineScope,
    worktree: String,
    instance_id: String,
    client_token: String,
    expires_at: u32,
    address: Option<String>,
}

impl CloudMachineView {
    fn from_provider(m: &Ec2Machine) -> Result<Self, CommandError> {
        Ok(Self {
            scope: CloudMachineScope {
                profile: m.scope.profile.clone(),
                account: m.scope.account.clone(),
                region: m.scope.region.clone(),
            },
            worktree: m.worktree.clone(),
            instance_id: m.instance_id.clone(),
            client_token: m.client_token.clone(),
            expires_at: m
                .expires_at
                .try_into()
                .map_err(|_| invalid("Invalid EC2 expiry"))?,
            address: m.address.clone(),
        })
    }
}

fn invalid(s: &str) -> CommandError {
    CommandError::new(ErrorCode::InvalidArgument, s)
}
fn failed(e: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::CheckFailed, e.to_string())
}
fn now() -> Result<u32, CommandError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(failed)?
        .as_secs()
        .try_into()
        .map_err(failed)
}

pub(crate) struct Machines {
    directory: PathBuf,
    clis: Clis,
}
impl Machines {
    pub(crate) fn new(directory: PathBuf, clis: Clis) -> Self {
        Self { directory, clis }
    }

    async fn inventory(&self, scope: &CloudMachineScope) -> Result<Vec<Ec2Machine>, CommandError> {
        self.clis.ec2_machines(&scope.into()).await.map_err(failed)
    }
    async fn current(&self, receipt: &CloudMachineView) -> Result<Ec2Machine, CommandError> {
        let rows = self.inventory(&receipt.scope).await?;
        for row in rows {
            let actual = CloudMachineView::from_provider(&row)?;
            if actual.instance_id == receipt.instance_id
                && actual.worktree == receipt.worktree
                && actual.client_token == receipt.client_token
                && actual.expires_at == receipt.expires_at
            {
                return Ok(row);
            }
        }
        Err(failed(
            "The instance or its ownership tags changed. Refresh the inventory.",
        ))
    }
    async fn create(
        &self,
        ask: &CloudMachineAsk,
        folder: &Path,
    ) -> Result<CloudMachineView, CommandError> {
        let mut book = Book::open(&self.directory)?;
        let rows = self.inventory(&ask.scope).await?;
        let time = now()?;
        let clis = self.clis.clone();
        book.reconcile(ask, folder, &rows, time, move |scope, token| {
            let clis = clis.clone();
            async move { clis.ec2_launch_state(&scope, &token).await }
        })
        .await?;
        let (request, fresh) = book.reserve(ask, folder, &rows, now()?)?;
        if let Some(existing) = rows
            .iter()
            .find(|m| m.worktree == ask.worktree && m.client_token == request.client_token)
        {
            if existing.expires_at != request.expires_at {
                return Err(failed(
                    "The provider's launch expiry differs from the reserved expiry.",
                ));
            }
            book.observed(existing, now()?)?;
            return CloudMachineView::from_provider(existing);
        }
        let machine = match self.clis.ec2_create(&request).await {
            Ok(machine) => machine,
            Err(Ec2CreateError::Rejected(reason)) => {
                // A rejection on a retry says nothing about the first dispatch.
                if fresh {
                    book.rejected(&request.client_token)?;
                }
                return Err(failed(reason));
            }
            Err(Ec2CreateError::Uncertain(reason)) => return Err(failed(reason)),
        };
        book.observed(&machine, now()?)?;
        CloudMachineView::from_provider(&machine)
    }
}

fn safe_word(text: &str, max: usize) -> bool {
    !text.is_empty()
        && text.len() <= max
        && !text.starts_with('-')
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

impl CloudMachineAsk {
    fn validate(&self) -> Result<(), CommandError> {
        if !(1..=24).contains(&self.ttl_hours)
            || !safe_word(&self.worktree, 128)
            || !safe_word(&self.scope.profile, 64)
            || self.scope.account.len() != 12
            || !self.scope.account.bytes().all(|b| b.is_ascii_digit())
            || !safe_word(&self.scope.region, 32)
            || ![
                &self.image_id,
                &self.instance_type,
                &self.subnet_id,
                &self.security_group_id,
                &self.key_name,
            ]
            .iter()
            .all(|s| safe_word(s, 255))
        {
            return Err(invalid(
                "Invalid EC2 scope, worktree, launch settings or 1–24 hour expiry.",
            ));
        }
        Ok(())
    }

    fn question(&self, folder: &Path) -> String {
        format!(
            "Create one billable EC2 instance?\n\nProject: {}\nFolder: {}\nAWS profile: {}\nAccount: {}\nRegion: {}\nAMI: {}\nType: {}\nSubnet: {}\nSecurity group: {}\nSSH key pair: {}\nExpiry: {} hours\n\nAWS bills this account until the instance is terminated.",
            self.worktree,
            folder.display(),
            self.scope.profile,
            self.scope.account,
            self.scope.region,
            self.image_id,
            self.instance_type,
            self.subnet_id,
            self.security_group_id,
            self.key_name,
            self.ttl_hours
        )
    }
}

async fn approve<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    question: String,
    action: &'static str,
) -> Result<(), CommandError> {
    let yes = tauri::async_runtime::spawn_blocking(move || {
        use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
        app.dialog()
            .message(question)
            .title("Worktree machines")
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(
                action.into(),
                "Cancel".into(),
            ))
            .blocking_show()
    })
    .await
    .map_err(failed)?;
    if yes {
        Ok(())
    } else {
        Err(CommandError::new(ErrorCode::Cancelled, "Cancelled"))
    }
}

async fn approved_create(
    machines: &Machines,
    ask: &CloudMachineAsk,
    resolve: impl Fn() -> Result<PathBuf, CommandError>,
    consent: impl AsyncFnOnce(String) -> Result<(), CommandError>,
) -> Result<CloudMachineView, CommandError> {
    ask.validate()?;
    let folder = resolve()?;
    consent(ask.question(&folder)).await?;
    if resolve()? != folder {
        return Err(failed("The project folder changed during confirmation."));
    }
    machines.create(ask, &folder).await
}

fn project_folder(projects: &ProjectsState, id: &str) -> Result<PathBuf, CommandError> {
    let scope = crate::fs::resolve_scope(projects, id)?;
    if scope.host != tauminus_domain::HostRef::Local || scope.root.is_network() {
        return Err(invalid("Choose a local project."));
    }
    let folder = std::fs::canonicalize(scope.root.as_str()).map_err(failed)?;
    if !folder.is_dir() {
        return Err(invalid("The project folder is unavailable."));
    }
    Ok(folder)
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn cloud_machine_create<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    machines: State<'_, Machines>,
    projects: State<'_, ProjectsState>,
    ask: CloudMachineAsk,
) -> Result<CloudMachineView, CommandError> {
    approved_create(
        &machines,
        &ask,
        || project_folder(&projects, &ask.worktree),
        async |question| approve(app, question, "Create instance").await,
    )
    .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn cloud_machine_scopes(
    machines: State<'_, Machines>,
) -> Result<Vec<CloudMachineScope>, CommandError> {
    Ok(Book::open(&machines.directory)?.scopes())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn cloud_machine_list(
    machines: State<'_, Machines>,
    scope: CloudMachineScope,
) -> Result<Vec<CloudMachineView>, CommandError> {
    machines
        .inventory(&scope)
        .await?
        .iter()
        .map(CloudMachineView::from_provider)
        .collect()
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn cloud_machine_terminate<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    machines: State<'_, Machines>,
    machine: CloudMachineView,
) -> Result<(), CommandError> {
    approved_termination(&machines, &machine, async |question| {
        approve(app, question, "Terminate instance").await
    })
    .await
}

async fn approved_termination(
    machines: &Machines,
    machine: &CloudMachineView,
    consent: impl AsyncFnOnce(String) -> Result<(), CommandError>,
) -> Result<(), CommandError> {
    let target = machines.current(machine).await?;
    consent(format!("Permanently terminate EC2 instance {} for worktree {} in account {}, region {}, profile {}?", target.instance_id,target.worktree,target.scope.account,target.scope.region,target.scope.profile)).await?;
    let mut book = Book::open(&machines.directory)?;
    // EC2 can acknowledge shutting-down before the instance disappears.
    // Keep the observed reservation until reconciliation checks the native token.
    book.observed(&target, now()?)?;
    machines.clis.ec2_terminate(&target).await.map_err(failed)
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudMachineSshView {
    address: String,
    host_key: String,
    config_path: String,
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn cloud_machine_ssh(
    machines: State<'_, Machines>,
    machine: CloudMachineView,
) -> Result<CloudMachineSshView, CommandError> {
    let target = machines.current(&machine).await?;
    if target.expires_at <= u64::from(now()?) {
        return Err(failed("The machine has expired."));
    }
    let key = machines.clis.ec2_host_key(&target).await.map_err(failed)?;
    if target.expires_at <= u64::from(now()?) {
        return Err(failed(
            "The machine expired while EC2 was retrieving its console key.",
        ));
    }
    let address = target
        .address
        .as_deref()
        .ok_or_else(|| failed("EC2 has no machine address yet."))?;
    trust::config(&machines.directory, &target, address, &key)
}

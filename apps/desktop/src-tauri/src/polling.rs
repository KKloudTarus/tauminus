// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Device-local issue subscriptions. Each provider advances its own durable cursor.
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::{Projects, agents::StartRequest, ports::HostExec, state::StateStore};
use tauminus_domain::{HostRef, ProjectId, agent_launch::AgentCli};
use tauri::State;
use tokio::sync::{Mutex, MutexGuard};

use crate::{
    ipc::{CommandError, ErrorCode},
    projects::{ProjectsState, invalid},
    settings::StateDb,
};
mod provider;
#[cfg(test)]
mod tests;
#[cfg_attr(unix, path = "polling/witness_unix.rs")]
pub(crate) mod witness;
#[cfg(test)]
pub(crate) use tests::{AfterClaim, before_poll_launch_ack};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum PollProvider {
    Github,
    Linear,
}

impl PollProvider {
    fn key(self) -> String {
        match self {
            Self::Github => "automation.github",
            Self::Linear => "automation.linear",
        }
        .into()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PollTarget {
    project_id: String,
    source: String,
}

#[derive(Clone, Serialize, Deserialize)]
struct Rule {
    target: PollTarget,
    folder: String,
    #[serde(default)]
    directory: Option<[u64; 2]>,
    source_id: String,
    viewer: String,
    cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt: Option<Attempt>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Attempt {
    id: String,
    prior_cursor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    label: Option<String>,
}

#[derive(Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PollRecovery {
    attempt_id: String,
    label: Option<String>,
}

#[derive(Serialize, Type)]
pub(crate) struct PollSubscription {
    #[serde(flatten)]
    target: PollTarget,
    #[serde(skip_serializing_if = "Option::is_none")]
    recovery: Option<PollRecovery>,
}

pub(crate) struct Claimed {
    pub(crate) directory: tauminus_pty::TransferDirectory,
    pub(crate) cwd: std::path::PathBuf,
    pub(crate) witness: witness::Witness,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct PollTicket {
    provider: PollProvider,
    id: String,
}

#[derive(Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PollDelivery {
    project_id: String,
    folder: String,
    label: String,
    ticket: PollTicket,
}

#[derive(Clone)]
struct Pending {
    offer: PollDelivery,
    previous: String,
    from_cursor: Option<String>,
    next: Rule,
}

impl Pending {
    fn matches(&self, page: &provider::Page) -> bool {
        page.viewer == self.next.viewer
            && page.source_id == self.next.source_id
            && page.issues.iter().any(|issue| {
                Some(&issue.cursor) == self.next.cursor.as_ref()
                    && issue.actor.as_deref() == Some(self.next.viewer.as_str())
                    && issue.label == self.offer.label
            })
    }
}

pub(crate) struct Polling {
    exec: Arc<dyn HostExec>,
    github: Mutex<Option<Pending>>,
    linear: Mutex<Option<Pending>>,
}

fn store_error(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::StoreFailed, error.to_string())
}

fn store(db: &StateDb) -> Result<&dyn StateStore, CommandError> {
    db.store.as_deref().map_err(store_error)
}

fn stale() -> CommandError {
    CommandError::new(
        ErrorCode::Stale,
        "The polling subscription or delivery has changed.",
    )
}

async fn read_rule(
    store: &dyn StateStore,
    provider: PollProvider,
) -> Result<(Option<String>, Option<Rule>), CommandError> {
    let raw = store.setting(provider.key()).await.map_err(store_error)?;
    let rule = raw
        .as_deref()
        .map(serde_json::from_str)
        .transpose()
        .map_err(store_error)?
        .flatten();
    Ok((raw, rule))
}

async fn save(
    store: &dyn StateStore,
    provider: PollProvider,
    previous: Option<String>,
    rule: Option<&Rule>,
) -> Result<(), CommandError> {
    let json = serde_json::to_string(&rule).map_err(store_error)?;
    replace(store, provider, previous, json).await
}

async fn replace(
    store: &dyn StateStore,
    provider: PollProvider,
    previous: Option<String>,
    json: String,
) -> Result<(), CommandError> {
    if !store
        .swap_setting(provider.key(), previous.clone(), json.clone())
        .await
        .map_err(store_error)?
    {
        return Err(stale());
    }
    if let Err(error) = store.make_durable().await {
        // The CAS is already visible. No process was admitted, so restore the
        // old cursor unless another writer has since replaced this value.
        let prior = previous.unwrap_or_else(|| "null".to_owned());
        if !store
            .swap_setting(provider.key(), Some(json), prior)
            .await
            .map_err(store_error)?
        {
            return Err(stale());
        }
        return Err(store_error(error));
    }
    Ok(())
}

// A failed checkpoint must leave a known-unstarted issue retryable. Never
// write the consumed cursor back as compensation for this reverse CAS.
async fn restore_unstarted(
    store: &dyn StateStore,
    provider: PollProvider,
    claimed: String,
    previous: String,
) -> Result<(), CommandError> {
    if !store
        .swap_setting(provider.key(), Some(claimed), previous)
        .await
        .map_err(store_error)?
    {
        return Err(stale());
    }
    store.make_durable().await.map_err(store_error)
}

async fn folder(projects: &Projects, target: &PollTarget) -> Result<String, CommandError> {
    let id = ProjectId::parse(&target.project_id).map_err(invalid)?;
    if id.is_home() {
        return Err(invalid("Choose a saved project on This computer."));
    }
    #[cfg(unix)]
    let selected = projects.shell_folder(&id).await?;
    #[cfg(windows)]
    let selected = projects.local_shell_path(&id).await?;
    Ok(selected.as_str().to_owned())
}

fn directory(path: &str) -> Result<(tauminus_pty::TransferDirectory, [u64; 2]), CommandError> {
    let held = tauminus_pty::TransferDirectory::open_local(std::path::Path::new(path))
        .map_err(|_| stale())?;
    let cwd = held.io_path().map_err(|_| stale())?;
    let (_, id) = tauminus_pty::open_pinned_directory(&cwd).map_err(|_| stale())?;
    Ok((held, [id.device, id.inode]))
}

impl Polling {
    pub(crate) fn new(exec: Arc<dyn HostExec>) -> Self {
        Self {
            exec,
            github: Mutex::new(None),
            linear: Mutex::new(None),
        }
    }

    fn slot(&self, provider: PollProvider) -> &Mutex<Option<Pending>> {
        match provider {
            PollProvider::Github => &self.github,
            PollProvider::Linear => &self.linear,
        }
    }

    async fn configure(
        &self,
        store: &dyn StateStore,
        projects: &ProjectsState,
        provider: PollProvider,
        target: Option<PollTarget>,
    ) -> Result<(), CommandError> {
        let mut slot = self.slot(provider).lock().await;
        let (previous, rule) = read_rule(store, provider).await?;
        if target.as_ref() == rule.as_ref().map(|r| &r.target) {
            return Ok(());
        }
        let rule = if let Some(target) = target {
            let projects = projects.projects()?;
            let path = folder(projects, &target).await?;
            let (_selected, id) = directory(&path)?;
            let page = provider
                .read(self.exec.as_ref(), &target.source, None, true)
                .await?;
            if folder(projects, &target).await? != path || directory(&path)?.1 != id {
                return Err(stale());
            }
            Some(Rule {
                target,
                folder: path,
                directory: Some(id),
                source_id: page.source_id,
                viewer: page.viewer,
                cursor: page.issues.into_iter().next().map(|issue| issue.cursor),
                attempt: None,
            })
        } else {
            None
        };
        *slot = None;
        save(store, provider, previous, rule.as_ref()).await
    }

    async fn poll(
        &self,
        store: &dyn StateStore,
        projects: &ProjectsState,
        provider: PollProvider,
        root: &std::path::Path,
    ) -> Result<Option<PollDelivery>, CommandError> {
        let mut slot = self.slot(provider).lock().await;
        let (raw, rule) = read_rule(store, provider).await?;
        let (Some(previous), Some(mut rule)) = (raw, rule) else {
            return Ok(None);
        };
        let previous = if let Some(attempt) = rule.attempt.take() {
            let receipt = witness::path(root, &attempt.id).map_err(store_error)?;
            let mut outcome = witness::outcome(&receipt).map_err(store_error)?;
            // The desktop can exit while its native launch outcome is being flushed.
            for _ in 0..20 {
                if outcome.is_some() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                outcome = witness::outcome(&receipt).map_err(store_error)?;
            }
            let started = match outcome {
                Some(started) => started,
                None if witness::abandoned(&receipt).map_err(store_error)? => {
                    return Err(store_error(
                        "A launch was interrupted. Open Local issue polling in Settings to review it.",
                    ));
                }
                None => {
                    return Err(store_error(
                        "the previous polling launch is awaiting confirmation",
                    ));
                }
            };
            if !started {
                rule.cursor = attempt.prior_cursor;
            }
            let complete = serde_json::to_string(&rule).map_err(store_error)?;
            restore_unstarted(store, provider, previous, complete.clone()).await?;
            let _ = std::fs::remove_file(receipt);
            complete
        } else {
            previous
        };
        if folder(projects.projects()?, &rule.target).await? != rule.folder
            || Some(directory(&rule.folder)?.1) != rule.directory
        {
            return Err(stale());
        }
        let page = provider
            .read(
                self.exec.as_ref(),
                &rule.target.source,
                rule.cursor.as_deref(),
                false,
            )
            .await?;
        if page.source_id != rule.source_id || page.viewer != rule.viewer {
            return Err(CommandError::new(
                ErrorCode::Stale,
                "The provider account or project changed. Review the subscription before enabling it again.",
            ));
        }
        if let Some(pending) = slot
            .as_ref()
            .filter(|p| p.previous == previous && p.matches(&page))
        {
            return Ok(Some(pending.offer.clone()));
        }
        *slot = None;
        let from_cursor = rule.cursor.clone();
        if page.issues.is_empty() {
            return Ok(None);
        }
        for issue in page.issues {
            rule.cursor = Some(issue.cursor);
            if issue.actor.as_deref() == Some(rule.viewer.as_str()) {
                let offer = PollDelivery {
                    project_id: rule.target.project_id.clone(),
                    folder: rule.folder.clone(),
                    label: issue.label,
                    ticket: PollTicket {
                        provider,
                        id: format!("{:032x}", rand::random::<u128>()),
                    },
                };
                *slot = Some(Pending {
                    offer: offer.clone(),
                    previous,
                    from_cursor,
                    next: rule,
                });
                return Ok(Some(offer));
            }
        }
        save(store, provider, Some(previous), Some(&rule)).await?;
        Ok(None)
    }

    pub(crate) async fn admit<'a>(
        &'a self,
        store: &'a dyn StateStore,
        ticket: &PollTicket,
        request: &mut StartRequest,
    ) -> Result<Admitted<'a>, CommandError> {
        let slot = self.slot(ticket.provider).lock().await;
        let pending = slot
            .as_ref()
            .filter(|pending| pending.offer.ticket == *ticket)
            .ok_or_else(stale)?;
        if request.host != HostRef::Local
            || request.cli != AgentCli::ClaudeCode
            || request.executable.is_some()
            || !request.args.is_empty()
            || request.project.as_ref().map(ProjectId::as_str)
                != Some(pending.offer.project_id.as_str())
            || request.folder.as_deref() != Some(pending.offer.folder.as_str())
        {
            return Err(invalid(
                "A polled issue can only open its configured local supervised agent.",
            ));
        }
        let provider = match ticket.provider {
            PollProvider::Github => "GitHub",
            PollProvider::Linear => "Linear",
        };
        request.mode = tauminus_domain::agent_launch::AgentMode::Supervised;
        request.args = vec![format!(
            "Review {provider} issue {} with the user.",
            pending.offer.label
        )];
        let pending = pending.clone();
        Ok(Admitted {
            _slot: slot,
            pending,
            store,
            exec: self.exec.as_ref(),
        })
    }
}

// Hold the per-provider lock through PTY creation so disable and launch have a
// definite order. A crash after the durable claim cannot launch a duplicate.
pub(crate) struct Admitted<'a> {
    _slot: MutexGuard<'a, Option<Pending>>,
    exec: &'a dyn HostExec,
    pending: Pending,
    store: &'a dyn StateStore,
}

impl Admitted<'_> {
    fn armed_rule(&self, id: &str) -> Rule {
        let mut rule = self.pending.next.clone();
        rule.attempt = Some(Attempt {
            id: id.to_owned(),
            prior_cursor: self.pending.from_cursor.clone(),
            label: Some(self.pending.offer.label.clone()),
        });
        rule
    }

    pub(crate) async fn resolved(&self, id: &str, started: bool) -> Result<(), CommandError> {
        let armed = serde_json::to_string(&self.armed_rule(id)).map_err(store_error)?;
        let settled = if started {
            serde_json::to_string(&self.pending.next).map_err(store_error)?
        } else {
            self.pending.previous.clone()
        };
        restore_unstarted(
            self.store,
            self.pending.offer.ticket.provider,
            armed,
            settled,
        )
        .await
    }

    pub(crate) async fn claim(
        &self,
        projects: &Projects,
        root: &std::path::Path,
    ) -> Result<Claimed, CommandError> {
        let next = &self.pending.next;
        let fresh = self
            .pending
            .offer
            .ticket
            .provider
            .read(
                self.exec,
                &next.target.source,
                self.pending.from_cursor.as_deref(),
                false,
            )
            .await?;
        if !self.pending.matches(&fresh) {
            return Err(stale());
        }
        let path = folder(projects, &next.target).await?;
        if path != next.folder {
            return Err(stale());
        }
        let (held, id) = directory(&path)?;
        let cwd = held.io_path().map_err(|_| stale())?;
        if Some(id) != next.directory {
            return Err(stale());
        }
        let witness = {
            let root = root.to_owned();
            tauri::async_runtime::spawn_blocking(move || witness::Witness::arm(&root))
                .await
                .map_err(store_error)?
                .map_err(store_error)?
        };
        let armed = self.armed_rule(&witness.id);
        let next = &armed;
        let saved = save(
            self.store,
            self.pending.offer.ticket.provider,
            Some(self.pending.previous.clone()),
            Some(next),
        )
        .await;
        if let Err(error) = saved {
            let receipt = witness.path.clone();
            drop(witness);
            let _ = std::fs::remove_file(receipt);
            return Err(error);
        }
        Ok(Claimed {
            directory: held,
            cwd,
            witness,
        })
    }
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn polling_target(
    paths: State<'_, crate::Paths>,
    polling: State<'_, Polling>,
    db: State<'_, StateDb>,
    provider: PollProvider,
) -> Result<Option<PollSubscription>, CommandError> {
    let _slot = polling.slot(provider).lock().await;
    let Some(rule) = read_rule(store(&db)?, provider).await?.1 else {
        return Ok(None);
    };
    let recovery = match rule.attempt {
        Some(attempt) => {
            let path = witness::path(&paths.config_dir, &attempt.id).map_err(store_error)?;
            witness::abandoned(&path)
                .map_err(store_error)?
                .then_some(PollRecovery {
                    attempt_id: attempt.id,
                    label: attempt.label,
                })
        }
        None => None,
    };
    Ok(Some(PollSubscription {
        target: rule.target,
        recovery,
    }))
}

/// The user elected to continue past one ambiguous launch. Its cursor already
/// points at that issue. Neither the interrupted issue nor its ticket is reissued.
#[tauri::command]
#[specta::specta]
pub(crate) async fn polling_skip_uncertain(
    paths: State<'_, crate::Paths>,
    polling: State<'_, Polling>,
    db: State<'_, StateDb>,
    provider: PollProvider,
    attempt_id: String,
) -> Result<(), CommandError> {
    let mut slot = polling.slot(provider).lock().await;
    let store = store(&db)?;
    let (raw, rule) = read_rule(store, provider).await?;
    let (Some(previous), Some(mut rule)) = (raw, rule) else {
        return Err(stale());
    };
    let attempt = rule
        .attempt
        .take()
        .filter(|a| a.id == attempt_id)
        .ok_or_else(stale)?;
    let path = witness::path(&paths.config_dir, &attempt.id).map_err(store_error)?;
    if !witness::abandoned(&path).map_err(store_error)? {
        return Err(stale());
    }
    save(store, provider, Some(previous), Some(&rule)).await?;
    *slot = None;
    let _ = std::fs::remove_file(path);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn polling_configure(
    polling: State<'_, Polling>,
    db: State<'_, StateDb>,
    projects: State<'_, ProjectsState>,
    provider: PollProvider,
    target: Option<PollTarget>,
) -> Result<(), CommandError> {
    polling
        .configure(store(&db)?, &projects, provider, target)
        .await
}

#[tauri::command]
#[specta::specta]
pub(crate) async fn polling_next(
    paths: State<'_, crate::Paths>,
    polling: State<'_, Polling>,
    db: State<'_, StateDb>,
    projects: State<'_, ProjectsState>,
    provider: PollProvider,
) -> Result<Option<PollDelivery>, CommandError> {
    polling
        .poll(store(&db)?, &projects, provider, &paths.config_dir)
        .await
}

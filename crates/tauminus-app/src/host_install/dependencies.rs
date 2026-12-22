// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What a host has of the agent CLIs, against the newest release of each (spec 22.3).

use super::{HostFacts, HostInstalls, HostRef, InstallLease, Mutex, OsFamily, Refusal};
use crate::state::StateError;
use std::collections::HashSet;
use std::sync::PoisonError;
use tauminus_domain::agent_release;
use tauminus_domain::preflight::{CheckStatus, HostInventory, LatestRelease};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DependencyStatus {
    /// The host has not been checked for it yet.
    NotChecked,
    NotInstalled,
    /// Found, with no way yet to tell whether a newer version exists.
    Installed,
    UpToDate,
    UpdateAvailable,
    Unsupported,
    CheckFailed,
}

#[derive(Debug, PartialEq, Eq)]
pub struct HostDependency {
    pub id: &'static str,
    pub status: DependencyStatus,
    pub version: Option<String>,
    pub available_version: Option<String>,
    pub source: Option<String>,
    pub reason: Option<String>,
    pub instructions: Option<String>,
    pub checked_ms: Option<i64>,
}

pub fn dependencies(inventory: &HostInventory) -> Vec<HostDependency> {
    agent_release::AGENT_CLIS
        .map(|id| dependency(inventory, id))
        .into()
}

fn dependency(inventory: &HostInventory, id: &'static str) -> HostDependency {
    use DependencyStatus as S;
    let probe = inventory.probe(id);
    let binary = probe.and_then(|p| p.data.iter().find(|d| d.name == id));
    let version = binary.and_then(|d| d.version.clone());
    let status = match probe.map(|p| p.status) {
        None => S::NotChecked,
        Some(CheckStatus::Failed) => S::CheckFailed,
        Some(CheckStatus::Unsupported) => S::Unsupported,
        Some(CheckStatus::NotFound | CheckStatus::Found) if binary.is_none() => S::NotInstalled,
        Some(CheckStatus::NotFound | CheckStatus::Found) => S::Installed,
    };
    let mut row = HostDependency {
        id, status, version, available_version: None,
        source: binary.map(|d| d.path.clone()), reason: probe.and_then(|p| p.reason.clone()),
        checked_ms: probe.map(|p| p.checked_ms),
        instructions: Some(match id {
            "claude" => "Check the Claude Code installation method on this host. Follow the matching update instructions at https://code.claude.com/docs/en/setup.",
            "codex" => "Check how Codex CLI was installed on this host. Follow the matching instructions at https://developers.openai.com/codex/cli/.",
            "opencode" => "Check the OpenCode installation method on this host, then follow its instructions at https://opencode.ai/docs/.",
            _ => "Use the Gemini CLI instructions for the installation method on this host at https://geminicli.com/docs/get-started/installation/.",
        }.to_owned()),
    };
    // A clean negative probe's own reason says what the state already says.
    if status == S::NotInstalled
        && row.reason.as_deref() == Some(crate::preflight::Reason::NotInstalled.message())
    {
        row.reason = None;
    }
    if let Some((_, manager)) = inventory
        .agent_sources
        .get(id)
        .filter(|(path, _)| binary.is_some_and(|d| d.path == *path))
    {
        row.source = Some(manager.clone());
        row.instructions = Some(format!(
            "Use the {} that provides {} on this host. {}",
            manager,
            id,
            row.instructions.as_deref().unwrap_or("")
        ));
    }
    // A CLI whose package was not identified keeps only its path as the source.
    // Only a read from the check that found this copy applies: a copy found since, by a
    // connect check, has not been compared with any release yet.
    if row.status == S::Installed
        && let Some(latest) = inventory.agent_latest.get(id)
        && probe.is_some_and(|p| p.checked_ms == latest.checked_ms)
    {
        newest_release(&mut row, latest);
    }
    row
}

/// What each CLI keeps of the registry's answer: a copy on its own channel (Nix store,
/// Homebrew formula) keeps nothing, and its earlier read is dropped. So does a copy the
/// facts read did not resolve to its file (a space in its path, for one): its layout is
/// unknown, and it may be such a copy. With no facts read at all (Windows) every CLI
/// follows npm.
fn latest_releases(
    answers: Vec<(&'static str, Result<String, String>)>,
    facts: Option<&HostFacts>,
    at: i64,
) -> Vec<(String, Option<LatestRelease>)> {
    answers
        .into_iter()
        .map(|(cli, answer)| {
            let source = facts
                .and_then(|f| f.agent_sources.get(cli))
                .map(|(_, layout)| layout.as_str());
            // The copy the read resolved, if any. With no facts read every CLI follows npm.
            let path = facts.map(|f| f.agent_inspected.get(cli));
            let inspected = path.is_none_or(|path| path.is_some());
            if !inspected || agent_release::package_for(cli, source).is_none() {
                return (cli.to_owned(), None);
            }
            let (version, failed) = match answer.as_deref().map(agent_release::release) {
                Ok(Some(version)) => (Some(version.to_owned()), None),
                Ok(None) => (None, Some("the registry gave no plain version".to_owned())),
                Err(why) => (None, Some(why.to_owned())),
            };
            let read = LatestRelease {
                version,
                failed,
                checked_ms: at,
                path: path.flatten().cloned(),
            };
            (cli.to_owned(), Some(read))
        })
        .collect()
}

/// Stores this check's reads: a CLI's read replaces its earlier one, and a CLI that gets
/// none (its own channel) loses the earlier one. No reads (`None`) change nothing.
fn record_releases(
    inventory: &mut HostInventory,
    releases: Option<&[(String, Option<LatestRelease>)]>,
) {
    for (cli, read) in releases.into_iter().flatten() {
        match read {
            // Kept at once only where no link needs checking (no facts read: Windows). An
            // answer read through a link waits for `verify_releases`, so the stored inventory
            // never holds an answer that was not verified, even while the check runs.
            Some(read) if read.path.is_none() => {
                inventory.agent_latest.insert(cli.clone(), read.clone());
            }
            _ => {
                inventory.agent_latest.remove(cli);
            }
        }
    }
}

/// An installed CLI against the newest release its registry named at the last check.
fn newest_release(row: &mut HostDependency, latest: &LatestRelease) {
    use std::cmp::Ordering;
    if let Some(newest) = &latest.version {
        let standing = row
            .version
            .as_deref()
            .and_then(|have| agent_release::compare(have, newest));
        // Newer than the registry's newest is not proof of being current: it stays
        // Installed, so a wrong answer never reads as reassurance.
        match standing {
            Some(Ordering::Less) => {
                row.status = DependencyStatus::UpdateAvailable;
                row.available_version = Some(newest.clone());
            }
            Some(Ordering::Equal) => row.status = DependencyStatus::UpToDate,
            Some(Ordering::Greater) | None => {}
        }
    } else if let Some(why) = &latest.failed {
        row.reason = Some(format!("Could not read the newest release: {why}."));
    }
}

/// Keeps where each CLI this check probed comes from. A failed read changes nothing.
fn record_sources(inventory: &mut HostInventory, facts: &HostFacts) {
    for id in agent_release::AGENT_CLIS {
        if !inventory
            .probe(id)
            .is_some_and(|p| matches!(p.status, CheckStatus::Found | CheckStatus::NotFound))
        {
            continue;
        }
        if let Some(source) = facts.agent_sources.get(id) {
            inventory
                .agent_sources
                .insert(id.to_owned(), source.clone());
        } else {
            inventory.agent_sources.remove(id);
        }
    }
}

/// The hosts with a check under way.
pub(super) type Checking = Mutex<HashSet<HostRef>>;

fn checking(hosts: &Checking) -> std::sync::MutexGuard<'_, HashSet<HostRef>> {
    hosts.lock().unwrap_or_else(PoisonError::into_inner)
}

struct Check<'a>(&'a HostInstalls, &'a HostRef);
impl Drop for Check<'_> {
    fn drop(&mut self) {
        checking(&self.0.checking).remove(self.1);
    }
}

impl HostInstalls {
    pub async fn dependency_inventory(&self, host: &HostRef) -> Result<HostInventory, StateError> {
        self.preflight.inventory_get(host).await
    }

    /// Probes the host again and compares its agent CLIs with their newest releases.
    ///
    /// # Errors
    /// [`Refusal::InProgress`] while a check of the host runs, [`Refusal::HostChanged`] when its
    /// endpoint changed, and [`Refusal::ProbeFailed`] when nothing could be stored.
    pub async fn check_dependencies(&self, host: &HostRef) -> Result<HostInventory, Refusal> {
        let attempted = self
            .preflight
            .current_binding(host)
            .await
            .ok_or(Refusal::HostChanged)?;
        if !checking(&self.checking).insert(host.clone()) {
            return Err(Refusal::InProgress);
        }
        let _check = Check(self, host);
        let at = i64::try_from(self.clock.unix_ms()).unwrap_or(i64::MAX);
        let Ok(lease) = self.leases.lease(host).await else {
            return self
                .preflight
                .failed(
                    host,
                    crate::preflight::Reason::NotConnected,
                    at,
                    Ok(attempted),
                )
                .await
                .map_err(|_| Refusal::ProbeFailed);
        };
        if lease.binding != attempted {
            return Err(Refusal::HostChanged);
        }
        let (result, answers) = self.read_sources(host, &lease).await;
        // A Posix host whose facts were not read, or whose read could not trust its own
        // tools (`bootstrap bad`, which stops before the agent paths), stores nothing of this
        // check's reads: its install sources, and so which answers apply, are unknown. The
        // earlier reads stay stored but no longer match a probe, so no row uses them.
        let sources_read = result.as_ref().is_some_and(|facts| !facts.bootstrap_bad);
        let releases = answers
            .filter(|_| lease.family != OsFamily::Posix || sources_read)
            .map(|answers| latest_releases(answers, result.as_ref(), at));
        let binding = lease.binding.clone();
        let inventory = self
            .preflight
            .run_gated(
                host,
                lease.family,
                at,
                lease.binding.clone(),
                &*lease.exec,
                &|inventory| {
                    if let Some(facts) = &result {
                        record_sources(inventory, facts);
                    }
                    record_releases(inventory, releases.as_deref());
                    true
                },
            )
            .await
            .map(|(inventory, _)| inventory)
            .map_err(|_| Refusal::ProbeFailed)?;
        let first = result.as_ref();
        Ok(self
            .verify_releases(
                host,
                &lease,
                first,
                releases.as_deref(),
                binding,
                at,
                inventory,
            )
            .await)
    }

    /// The host's facts, read while npm is asked for every CLI's newest release: the
    /// requests need nothing from the host.
    async fn read_sources(
        &self,
        host: &HostRef,
        lease: &InstallLease,
    ) -> (
        Option<HostFacts>,
        Option<Vec<(&'static str, Result<String, String>)>>,
    ) {
        let facts = async {
            if lease.family == OsFamily::Posix {
                self.read_facts(host, lease).await
            } else {
                None
            }
        };
        tokio::join!(facts, self.npm_answers())
    }

    /// An answer read through a link is kept only for the copy that link still leads to.
    /// The probe that read the version ran after the facts read, so the answer must be for
    /// the executable that probe found (a later copy on PATH is another file), and the
    /// link is resolved again now, after the probe: an answer whose target changed, or
    /// can't be read, is dropped. Only then is it saved, under the writer lock, to the
    /// check's own stored row. Only a check holding such an answer pays for the second read.
    #[expect(
        clippy::too_many_arguments,
        reason = "the check's own host, lease, reads, binding and time"
    )]
    async fn verify_releases(
        &self,
        host: &HostRef,
        lease: &InstallLease,
        first: Option<&HostFacts>,
        releases: Option<&[(String, Option<LatestRelease>)]>,
        binding: Option<String>,
        at: i64,
        inventory: HostInventory,
    ) -> HostInventory {
        let (Some(first), Some(releases)) = (first, releases) else {
            return inventory;
        };
        let found = |inventory: &HostInventory, cli: &str, path: &str| {
            inventory
                .probe(cli)
                .filter(|p| p.checked_ms == at)
                .and_then(|p| p.data.iter().find(|d| d.name == cli))
                .is_some_and(|d| d.path == path)
        };
        let pending: Vec<(String, LatestRelease)> = releases
            .iter()
            .filter_map(|(cli, read)| {
                let read = read.as_ref()?;
                let path = read.path.as_deref()?;
                found(&inventory, cli, path).then(|| (cli.clone(), read.clone()))
            })
            .collect();
        if pending.is_empty() {
            return inventory;
        }
        let again = self.read_facts(host, lease).await;
        let verified: Vec<(String, LatestRelease)> = pending
            .into_iter()
            .filter(|(cli, _)| {
                let before = first.agent_targets.get(cli);
                let after = again.as_ref().and_then(|f| f.agent_targets.get(cli));
                before.is_some() && before == after
            })
            .collect();
        if verified.is_empty() {
            return inventory;
        }
        let add = |inventory: &mut HostInventory| {
            for (cli, read) in &verified {
                if read
                    .path
                    .as_deref()
                    .is_some_and(|path| found(inventory, cli, path))
                {
                    inventory.agent_latest.insert(cli.clone(), read.clone());
                }
            }
        };
        // Not saved (the host changed, the write failed): the caller gets what is stored.
        self.preflight
            .amend(host, binding.as_deref(), &add, at)
            .await
            .unwrap_or(inventory)
    }

    /// The newest release of every agent CLI's npm package, asked of all four on every
    /// check, whatever the host has, so the requests never tell which CLIs it has. They
    /// need nothing from the host, so they run while it is read. `None` when no registry
    /// is wired.
    async fn npm_answers(&self) -> Option<Vec<(&'static str, Result<String, String>)>> {
        let registry = self.releases.as_deref()?;
        let ask = |cli: &'static str| async move {
            let answer = match agent_release::package_for(cli, None) {
                Some(package) => registry.latest(&package).await,
                None => Err("no package".to_owned()),
            };
            (cli, answer)
        };
        let [claude, codex, opencode, gemini] = agent_release::AGENT_CLIS;
        let (a, b, c, d) = tokio::join!(ask(claude), ask(codex), ask(opencode), ask(gemini));
        Some(vec![a, b, c, d])
    }
}

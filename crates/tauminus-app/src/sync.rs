// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sync with the user's other devices (ADR 0030): merge the saved lists
//! with theirs, save the result here unless an edit came in meanwhile,
//! then publish it. No lock is held while the target is read or written.

use thiserror::Error;
use tokio::sync::Mutex;

use std::sync::Arc;

use crate::ports::{KeyDeriver, Merged, StoreError, SyncData, SyncError, SyncPart, SyncRemote};
use crate::trust::Prints;
use crate::trust::Trust;
use crate::vault::Vault;
use crate::{HostBook, HostBookError, Projects, ProjectsError, SnippetBook, SnippetBookError};

/// Merges tried before giving up to edits that keep coming in.
const ATTEMPTS: usize = 3;

#[derive(Debug, Error)]
pub enum SyncRunError {
    #[error(transparent)]
    Sync(#[from] SyncError),
    #[error(transparent)]
    Hosts(#[from] HostBookError),
    #[error(transparent)]
    Projects(#[from] ProjectsError),
    #[error(transparent)]
    Settings(#[from] crate::settings::SettingsBookError),
    #[error(transparent)]
    Snippets(#[from] SnippetBookError),
    #[error("the lists kept changing while syncing; try again")]
    Busy,
    #[error("the sync review list could not be saved: {0}")]
    Review(StoreError),
    #[error(transparent)]
    Vault(#[from] crate::vault::VaultError),
}

impl From<StoreError> for SyncRunError {
    fn from(error: StoreError) -> Self {
        Self::Hosts(HostBookError::Store(error))
    }
}

/// The vault identities a sync carries: those this device shares, and
/// how it derives a key's public half.
#[derive(Clone)]
pub struct SharedIdentities<'a> {
    pub vault: &'a Vault,
    pub deriver: Arc<dyn KeyDeriver>,
}

impl std::fmt::Debug for SharedIdentities<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedIdentities").finish_non_exhaustive()
    }
}

/// One sync at a time.
#[derive(Debug, Default)]
pub struct Syncer {
    settings: Option<Arc<crate::settings::SharedSettings>>,
    scope_unavailable: bool,
    running: Mutex<()>,
}

impl Syncer {
    /// Include shared settings when their versioned store opened.
    pub fn with_settings(mut self, settings: Option<Arc<crate::settings::SharedSettings>>) -> Self {
        self.scope_unavailable = settings.is_none();
        self.settings = settings;
        self
    }

    /// Merges, notes what the merge changes for `trust`, saves, publishes.
    /// A list edited while the merge ran is merged again, at most three
    /// times. The identities go first, then hosts, projects and snippets,
    /// each adopted once saved.
    ///
    /// # Errors
    /// The target, its objects, a newer device, invalid merged lists, the
    /// vault locked, or a save failing.
    pub async fn run(
        &self,
        hosts: &HostBook,
        snippets: &SnippetBook,
        projects: Option<&Projects>,
        identities: Option<&SharedIdentities<'_>>,
        trust: &Trust,
        remote: &dyn SyncRemote,
    ) -> Result<Merged, SyncRunError> {
        let _one = self.running.lock().await;
        let enabled = |key: &str| {
            self.settings
                .as_ref()
                .map_or(!self.scope_unavailable, |s| s.enabled(key))
        };
        let current_scope = || crate::ports::SyncScope {
            exclude_projects: !enabled("sync.projects"),
            exclude_settings: !enabled("sync.settings"),
            exclude_credentials: !enabled("sync.credentials"),
        };
        for _ in 0..ATTEMPTS {
            let scope = current_scope();
            let shared_identities = identities.filter(|_| !scope.exclude_credentials);
            let projects = projects.filter(|_| !scope.exclude_projects);
            let sync_settings = self.settings.as_ref().filter(|_| !scope.exclude_settings);
            let local = SyncData {
                scope,
                hosts: hosts.snapshot().await,
                snippets: snippets.snapshot().await,
                projects: projects.map_or_else(Default::default, |book| (*book.snapshot()).clone()),
                projects_unavailable: projects.is_none(),
                settings: match sync_settings {
                    Some(settings) => Some(settings.snapshot().await?),
                    None => None,
                },
                setting_devices: Default::default(),
                setting_alternatives: Default::default(),
                identities: match shared_identities {
                    Some(shared) => shared.vault.synced_identities().await?,
                    None => Vec::new(),
                },
            };
            let mut merged = remote.merge(local.clone()).await?;
            if current_scope() != scope {
                continue;
            }
            let (before, after) = match shared_identities {
                Some(shared) => {
                    // Read under one lock with the check that the shared
                    // identities are still what the merge began with.
                    match shared
                        .vault
                        .sync_prints(local.identities.clone(), merged.data.identities.clone())
                        .await?
                    {
                        Some(prints) => prints,
                        None => continue,
                    }
                }
                None => match identities {
                    Some(vault) => {
                        // Scope excludes transport. Local trust still needs the
                        // current fingerprints to keep outstanding identity reviews.
                        let prints = vault.vault.identity_prints(None).await?;
                        (prints.clone(), prints)
                    }
                    None => (Prints::new(), Prints::new()),
                },
            };
            // Noted before anything is saved: a crash after the save
            // leaves no change unseen.
            trust
                .note((&local, &before), (&merged.data, &after))
                .await
                .map_err(SyncRunError::Review)?;
            // Each part saved is adopted at once: a sync that stops after
            // this compares against what this device holds, so it never
            // takes another device's values for edits of its own.
            if let Some(shared) = shared_identities {
                match shared
                    .vault
                    .apply_synced(
                        local.identities.clone(),
                        merged.data.identities.clone(),
                        Arc::clone(&shared.deriver),
                    )
                    .await?
                {
                    Some(applied) => {
                        merged.notices.extend(applied.notices);
                        if !applied.refused.is_empty() {
                            remote.decline(applied.refused).await?;
                        }
                    }
                    None => continue,
                }
            }
            remote.adopt(SyncPart::Identities).await?;
            if !hosts
                .replace_if(&local.hosts, merged.data.hosts.clone())
                .await?
            {
                continue;
            }
            remote.adopt(SyncPart::Hosts).await?;
            if let Some(projects) = projects {
                // Hold the saved host snapshot through the project save.
                let inventory = hosts.reading().await;
                if !inventory.same_lists(&merged.data.hosts) {
                    continue;
                }
                let expected: Vec<_> = local.projects.synced().cloned().collect();
                let next = merged.data.projects.synced().cloned().collect();
                match projects.replace_synced_if(&expected, next).await {
                    Ok(true) => {}
                    Ok(false) => continue,
                    // A new local project may put the merge over a list limit.
                    Err(ProjectsError::Project(_)) if *projects.snapshot() != local.projects => {
                        continue;
                    }
                    Err(error) => return Err(error.into()),
                }
            }
            remote.adopt(SyncPart::Projects).await?;
            if !snippets
                .replace_if_hosts(
                    &local.snippets,
                    merged.data.snippets.clone(),
                    hosts,
                    &merged.data.hosts,
                )
                .await?
            {
                continue;
            }
            remote.adopt(SyncPart::Snippets).await?;
            if let (Some(settings), Some(before), Some(after)) =
                (sync_settings, local.settings, merged.data.settings.as_ref())
            {
                if !settings
                    .replace_if(
                        before,
                        after.clone(),
                        &merged.data.setting_devices,
                        &merged.data.setting_alternatives,
                    )
                    .await?
                {
                    continue;
                }
                remote.adopt(SyncPart::Settings).await?;
            }
            // A category can be switched off while the target is read or a
            // local part is saved. Start publication using the current choices.
            if current_scope() != scope {
                continue;
            }
            remote.publish().await?;
            return Ok(merged);
        }
        Err(SyncRunError::Busy)
    }
}

mod schedule;
mod service;
pub use schedule::{EVERY, SETTLE};
pub use service::{Report, Setup, Status, Summary, SyncService, SyncServiceError, Through, shown};

#[cfg(test)]
mod tests;

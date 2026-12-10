// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The vault records the GitHub and Linear issue readers sign in with
//! (spec 29-R1).
//!
//! A record is chosen per project, per device, or not at all. A project's own
//! choice is a `state.db` row keyed by the project id
//! (`forge.project.<service>.<project>`); the device's is the setting
//! `forge.githubCredential` or `forge.linearCredential`. Both stay on this
//! device: `state.db` never syncs, and the synced project document holds
//! neither. The project's choice wins, then the device's, then the CLI's own
//! sign-in. The chosen identity's password slot holds the token.
//!
//! The issue readers get the token through [`ForgeCredentials`] for one call
//! and hand it to the CLI in its own environment (`GH_TOKEN`,
//! `LINEAR_API_KEY`), never in its arguments. The web view sees the record's
//! id and name only.
//!
//! Complexity: one `state.db` row read (O(log n) in its rows), one settings
//! lookup (O(1)) and one vault record read (O(log n) in the identities) per
//! issue page. A project override costs one of at most
//! [`MAX_SETTINGS`](crate::state::MAX_SETTINGS) `state.db` setting rows.

use std::sync::Arc;

use tauminus_domain::agent_token::is_token_text;
use tauminus_domain::settings::Value;
use tauminus_domain::{IdentityId, ProjectId, SecretSlot};
use thiserror::Error;

use crate::ports::{BoxFuture, Secret};
use crate::settings::SettingsBook;
use crate::state::{StateError, StateStore};
use crate::vault::{Vault, VaultError};

/// Prefix of the `state.db` rows that hold a project's own choice. The
/// settings book skips rows that name no setting.
pub const PROJECT_ROW: &str = "forge.project.";

/// A service whose issues a project lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForgeService {
    Github,
    Linear,
}

impl ForgeService {
    /// The device setting that names its vault record.
    #[must_use]
    pub const fn setting(self) -> &'static str {
        match self {
            Self::Github => "forge.githubCredential",
            Self::Linear => "forge.linearCredential",
        }
    }

    /// The variable its CLI reads the token from.
    #[must_use]
    pub const fn variable(self) -> &'static str {
        match self {
            Self::Github => "GH_TOKEN",
            Self::Linear => "LINEAR_API_KEY",
        }
    }

    /// The `state.db` row that holds `project`'s own choice.
    #[must_use]
    pub fn project_row(self, project: &ProjectId) -> String {
        let service = match self {
            Self::Github => "github",
            Self::Linear => "linear",
        };
        format!("{PROJECT_ROW}{service}.{}", project.as_str())
    }

    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Github => "GitHub",
            Self::Linear => "Linear",
        }
    }
}

/// Why the chosen record could not sign the reader in. No variant holds or
/// repeats the secret.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ForgeCredentialError {
    #[error("Unlock the vault to read {} with the vault record chosen on this device.", .0.name())]
    Locked(ForgeService),
    #[error(
        "The vault record chosen for {} is gone or has no password. Choose another record or the signed-in CLI.", .0.name()
    )]
    Missing(ForgeService),
    #[error(
        "The vault record chosen for {} must hold one token of printable characters with no spaces or quotes.", .0.name()
    )]
    NotToken(ForgeService),
    #[error("The vault record chosen for {} could not be read: {}", .0.name(), .1)]
    Unavailable(ForgeService, String),
    #[error("This device's choice of vault record could not be read or saved: {0}")]
    Store(String),
    #[error("Choose a vault record by its id.")]
    BadRecord,
}

/// A token for one CLI call. Wiped when dropped; `Debug` never prints it.
pub struct ForgeToken(Secret);

impl ForgeToken {
    /// `None` unless `secret` is one word a CLI's environment can carry:
    /// not empty, one line, no quotes.
    #[must_use]
    pub fn new(secret: Secret) -> Option<Self> {
        is_token_text(&secret).then_some(Self(secret))
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Debug for ForgeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ForgeToken(..)")
    }
}

/// Finds the token the user chose for a project's service.
pub trait ForgeCredentials: Send + Sync + 'static {
    /// `Ok(None)` when neither the project nor the device chose a record:
    /// the CLI's own sign-in applies.
    fn token<'a>(
        &'a self,
        service: ForgeService,
        project: &'a ProjectId,
    ) -> BoxFuture<'a, Result<Option<ForgeToken>, ForgeCredentialError>>;

    /// Drops the project's own choices, when the project is removed.
    fn forget_project<'a>(
        &'a self,
        project: &'a ProjectId,
    ) -> BoxFuture<'a, Result<(), ForgeCredentialError>>;
}

/// What a project uses for one service, by record id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForgeChoice {
    /// The project's own choice; `None` uses the device's.
    pub project: Option<String>,
    /// The device's choice; `None` uses the CLI's own sign-in.
    pub device: Option<String>,
}

/// The setting names the record; the vault holds its secret.
pub struct VaultForgeCredentials {
    settings: Arc<SettingsBook>,
    vault: Arc<Vault>,
    /// `state.db`, for the projects' own choices; `None` when it did not
    /// open, and then only the device's choice applies.
    state: Option<Arc<dyn StateStore>>,
}

impl VaultForgeCredentials {
    #[must_use]
    pub fn new(
        settings: Arc<SettingsBook>,
        vault: Arc<Vault>,
        state: Option<Arc<dyn StateStore>>,
    ) -> Self {
        Self {
            settings,
            vault,
            state,
        }
    }

    /// The record this device chose for `service`, if any. O(1).
    #[must_use]
    pub fn chosen(&self, service: ForgeService) -> Option<String> {
        match self.settings.get(service.setting(), None) {
            Ok((Value::Text(id), _)) if !id.is_empty() => Some(id),
            _ => None,
        }
    }

    fn state(&self) -> Result<&Arc<dyn StateStore>, ForgeCredentialError> {
        self.state.as_ref().ok_or_else(|| {
            ForgeCredentialError::Store("this device's state file is unavailable".to_owned())
        })
    }

    /// What `project` uses for `service`. O(log n).
    ///
    /// # Errors
    /// [`ForgeCredentialError::Store`] when `state.db` cannot be read.
    pub async fn choice(
        &self,
        service: ForgeService,
        project: &ProjectId,
    ) -> Result<ForgeChoice, ForgeCredentialError> {
        let project = match &self.state {
            Some(state) => state
                .setting(service.project_row(project))
                .await
                .map_err(|e| store_error(&e))?
                .filter(|id| IdentityId::parse(id).is_ok()),
            None => None,
        };
        Ok(ForgeChoice {
            project,
            device: self.chosen(service),
        })
    }

    /// Sets `project`'s own record for `service`, or with `None` goes back
    /// to the device's choice. Checks the id's form only: a record that is
    /// gone is reported when the reader asks for it. O(log n).
    ///
    /// # Errors
    /// [`ForgeCredentialError::BadRecord`] for an id that cannot name a
    /// record, [`ForgeCredentialError::Store`] when `state.db` refuses.
    pub async fn set_choice(
        &self,
        service: ForgeService,
        project: &ProjectId,
        record: Option<&str>,
    ) -> Result<ForgeChoice, ForgeCredentialError> {
        let state = self.state()?;
        let row = service.project_row(project);
        match record {
            Some(id) => {
                if id.is_empty() || IdentityId::parse(id).is_err() {
                    return Err(ForgeCredentialError::BadRecord);
                }
                state
                    .put_setting(row, id.to_owned())
                    .await
                    .map_err(|e| store_error(&e))?;
            }
            None => {
                state
                    .delete_setting(row)
                    .await
                    .map_err(|e| store_error(&e))?;
            }
        }
        self.choice(service, project).await
    }

    /// The record `project` reads `service` with: its own, else the
    /// device's.
    async fn effective(
        &self,
        service: ForgeService,
        project: &ProjectId,
    ) -> Result<Option<String>, ForgeCredentialError> {
        let choice = self.choice(service, project).await?;
        Ok(choice.project.or(choice.device))
    }
}

fn store_error(error: &StateError) -> ForgeCredentialError {
    ForgeCredentialError::Store(error.to_string())
}

impl std::fmt::Debug for VaultForgeCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultForgeCredentials")
            .finish_non_exhaustive()
    }
}

impl ForgeCredentials for VaultForgeCredentials {
    fn token<'a>(
        &'a self,
        service: ForgeService,
        project: &'a ProjectId,
    ) -> BoxFuture<'a, Result<Option<ForgeToken>, ForgeCredentialError>> {
        Box::pin(async move {
            let Some(id) = self.effective(service, project).await? else {
                return Ok(None);
            };
            let credentials = self.vault.credentials(&id).await.map_err(|e| match e {
                VaultError::Locked => ForgeCredentialError::Locked(service),
                VaultError::Missing | VaultError::NoSuchIdentity(_) => {
                    ForgeCredentialError::Missing(service)
                }
                other => ForgeCredentialError::Unavailable(service, other.to_string()),
            })?;
            let secret = credentials
                .fetch(SecretSlot::Password)
                .await
                .map_err(|e| ForgeCredentialError::Unavailable(service, e.to_string()))?
                .ok_or(ForgeCredentialError::Missing(service))?;
            ForgeToken::new(secret)
                .map(Some)
                .ok_or(ForgeCredentialError::NotToken(service))
        })
    }

    fn forget_project<'a>(
        &'a self,
        project: &'a ProjectId,
    ) -> BoxFuture<'a, Result<(), ForgeCredentialError>> {
        Box::pin(async move {
            let Some(state) = &self.state else {
                return Ok(());
            };
            for service in [ForgeService::Github, ForgeService::Linear] {
                state
                    .delete_setting(service.project_row(project))
                    .await
                    .map_err(|e| store_error(&e))?;
            }
            Ok(())
        })
    }
}

#[cfg(test)]
pub(crate) mod tests;

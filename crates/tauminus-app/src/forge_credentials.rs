// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The vault records the GitHub and Linear issue readers sign in with
//! (spec 29-R1).
//!
//! This device's settings name one vault identity per service
//! (`forge.githubCredential`, `forge.linearCredential`). The identity's
//! password slot holds the token. The issue readers get it through
//! [`ForgeCredentials`] for one call and hand it to the CLI in its own
//! environment (`GH_TOKEN`, `LINEAR_API_KEY`), never in its arguments. The
//! web view sees the record's id and name only. With no record chosen the
//! readers run the CLI as before, signed in on its own.
//!
//! Complexity: one settings lookup (O(1)) and one vault record read
//! (O(log n) in the identities) per issue page.

use std::sync::Arc;

use tauminus_domain::SecretSlot;
use tauminus_domain::agent_token::is_token_text;
use tauminus_domain::settings::Value;
use thiserror::Error;

use crate::ports::{BoxFuture, Secret};
use crate::settings::SettingsBook;
use crate::vault::{Vault, VaultError};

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

/// Finds the token the user chose for a service.
pub trait ForgeCredentials: Send + Sync + 'static {
    /// `Ok(None)` when no record is chosen: the CLI's own sign-in applies.
    fn token(
        &self,
        service: ForgeService,
    ) -> BoxFuture<'_, Result<Option<ForgeToken>, ForgeCredentialError>>;
}

/// The setting names the record; the vault holds its secret.
pub struct VaultForgeCredentials {
    settings: Arc<SettingsBook>,
    vault: Arc<Vault>,
}

impl VaultForgeCredentials {
    #[must_use]
    pub fn new(settings: Arc<SettingsBook>, vault: Arc<Vault>) -> Self {
        Self { settings, vault }
    }

    /// The record chosen for `service`, if any. O(1).
    #[must_use]
    pub fn chosen(&self, service: ForgeService) -> Option<String> {
        match self.settings.get(service.setting(), None) {
            Ok((Value::Text(id), _)) if !id.is_empty() => Some(id),
            _ => None,
        }
    }
}

impl std::fmt::Debug for VaultForgeCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VaultForgeCredentials")
            .finish_non_exhaustive()
    }
}

impl ForgeCredentials for VaultForgeCredentials {
    fn token(
        &self,
        service: ForgeService,
    ) -> BoxFuture<'_, Result<Option<ForgeToken>, ForgeCredentialError>> {
        Box::pin(async move {
            let Some(id) = self.chosen(service) else {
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
}

#[cfg(test)]
pub(crate) mod tests;

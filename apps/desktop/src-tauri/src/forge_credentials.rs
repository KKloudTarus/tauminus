// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The vault record a project's issue readers sign in with (spec 29-R1):
//! its own, or this device's. The view sets and reads record ids only; the
//! backend reads the token.

use std::sync::Arc;

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::forge_credentials::{
    ForgeChoice, ForgeCredentialError, ForgeService, VaultForgeCredentials,
};
use tauminus_domain::ProjectId;
use tauri::State;

use crate::ipc::{CommandError, ErrorCode};
use crate::projects::ProjectsState;

/// The records' resolver; `None` when settings or the projects are
/// unavailable.
pub(crate) struct ForgeCredentialsState(pub(crate) Option<Arc<VaultForgeCredentials>>);

#[derive(Debug, Clone, Copy, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ForgeServiceSpec {
    Github,
    Linear,
}

impl From<ForgeServiceSpec> for ForgeService {
    fn from(spec: ForgeServiceSpec) -> Self {
        match spec {
            ForgeServiceSpec::Github => Self::Github,
            ForgeServiceSpec::Linear => Self::Linear,
        }
    }
}

/// What a project reads one service with, by vault record id.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ForgeCredentialView {
    /// The project's own record; `null` uses this device's default.
    credential_record: Option<String>,
    /// This device's default; `null` uses the CLI's own sign-in.
    device_credential_record: Option<String>,
}

impl From<ForgeChoice> for ForgeCredentialView {
    fn from(choice: ForgeChoice) -> Self {
        Self {
            credential_record: choice.project,
            device_credential_record: choice.device,
        }
    }
}

fn error(error: &ForgeCredentialError) -> CommandError {
    let code = match error {
        ForgeCredentialError::BadRecord => ErrorCode::InvalidArgument,
        _ => ErrorCode::StoreFailed,
    };
    CommandError::new(code, error.to_string())
}

/// The resolver and a project id that names a saved project.
fn resolve<'a>(
    state: &'a ForgeCredentialsState,
    projects: &ProjectsState,
    id: &str,
) -> Result<(&'a Arc<VaultForgeCredentials>, ProjectId), CommandError> {
    let credentials = state.0.as_ref().ok_or_else(|| {
        CommandError::new(
            ErrorCode::StoreFailed,
            "this device's settings are unavailable, so no vault record can be chosen",
        )
    })?;
    let id = ProjectId::parse(id)
        .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))?;
    projects.projects()?.find(&id).map_err(CommandError::from)?;
    Ok((credentials, id))
}

/// The record project `id` reads `service` with, and this device's default.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_forge_credential(
    state: State<'_, ForgeCredentialsState>,
    projects: State<'_, ProjectsState>,
    id: String,
    service: ForgeServiceSpec,
) -> Result<ForgeCredentialView, CommandError> {
    let (credentials, id) = resolve(&state, &projects, &id)?;
    credentials
        .choice(service.into(), &id)
        .await
        .map(Into::into)
        .map_err(|e| error(&e))
}

/// Sets project `id`'s own record for `service`; `null` uses this device's
/// default again. Kept in `state.db`, never synced.
#[tauri::command]
#[specta::specta]
pub(crate) async fn project_forge_credential_set(
    state: State<'_, ForgeCredentialsState>,
    projects: State<'_, ProjectsState>,
    id: String,
    service: ForgeServiceSpec,
    credential_record: Option<String>,
) -> Result<ForgeCredentialView, CommandError> {
    let (credentials, id) = resolve(&state, &projects, &id)?;
    credentials
        .set_choice(service.into(), &id, credential_record.as_deref())
        .await
        .map(Into::into)
        .map_err(|e| error(&e))
}

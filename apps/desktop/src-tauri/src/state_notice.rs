// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What the window says when `state.db` could not be used (ADR 0042): a
//! damaged file was set aside, or the file could not be opened and the user
//! may start empty. Nothing here deletes a file.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use specta::Type;
use tauminus_app::state::StateError;
use tauminus_store::state::{SqliteStateStore, StateRecoveryChoice};
use tauri::State;
use tokio::sync::Mutex;

use crate::ipc::{CommandError, ErrorCode};
use crate::settings::StateDb;

/// Where `state.db` is, and whether this run may replace it.
pub(crate) struct StateRecovery {
    folder: PathBuf,
    can_start_empty: bool,
    choice: Option<StateRecoveryChoice>,
    /// The user started empty in this run. The lock is held while the files
    /// move, so a second click waits and then finds nothing left to do.
    started: Mutex<bool>,
}

impl StateRecovery {
    pub(crate) fn new(folder: &Path, error: Option<&StateError>) -> Self {
        let choice = error
            .filter(|error| needs_a_choice(error))
            .and_then(|error| {
                SqliteStateStore::recovery_choice(folder, error)
                    .map_err(|error| {
                        tracing::warn!(%error, "cannot observe the workspace recovery choice");
                    })
                    .ok()
            });
        Self {
            folder: folder.to_owned(),
            can_start_empty: choice.is_some(),
            choice,
            started: Mutex::new(false),
        }
    }
}

/// Whether only the user can get past `error`. Any other failure leaves a
/// file that may be healthy, and the next start tries it again.
fn needs_a_choice(error: &StateError) -> bool {
    matches!(
        error,
        StateError::NewerVersion { .. }
            | StateError::NewerVersionWithWarning { .. }
            | StateError::Corrupt(_)
            | StateError::Quarantine(_)
            | StateError::TooLarge { .. }
            | StateError::TooLargeWithWarning { .. }
    )
}

#[derive(Debug, Clone, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum StateNoticeView {
    /// The file was set aside and an empty one is in use.
    SetAside {
        folder: String,
        files: Vec<String>,
        missing: Vec<String>,
        warnings: Vec<String>,
        generation: String,
    },
    /// The file could not be opened, so this run saves no device state.
    Unavailable {
        folder: String,
        reason: String,
        can_start_empty: bool,
    },
    /// The user started empty; the next start opens the new file.
    RestartNeeded,
}

fn store_failed(error: impl std::fmt::Display) -> CommandError {
    CommandError::new(ErrorCode::StoreFailed, error.to_string())
}

/// What to tell the user about `state.db`, or nothing. A file set aside is
/// reported at each start until the notice is dismissed.
#[tauri::command]
#[specta::specta]
pub(crate) async fn state_notice(
    db: State<'_, StateDb>,
    recovery: State<'_, StateRecovery>,
) -> Result<Option<StateNoticeView>, CommandError> {
    let reason = match &db.store {
        Ok(store) => {
            let notice = store.pending_notice().await.map_err(store_failed)?;
            return Ok(notice.map(|n| StateNoticeView::SetAside {
                generation: n.generation,
                folder: n.folder,
                files: n.files,
                missing: n.missing,
                warnings: n.warnings,
            }));
        }
        Err(reason) => reason,
    };
    if *recovery.started.lock().await {
        return Ok(Some(StateNoticeView::RestartNeeded));
    }
    Ok(Some(StateNoticeView::Unavailable {
        folder: recovery.folder.display().to_string(),
        reason: reason.clone(),
        can_start_empty: recovery.can_start_empty,
    }))
}

/// Stops reporting the file that was set aside. The file stays.
#[tauri::command]
#[specta::specta]
pub(crate) async fn state_notice_dismiss(
    db: State<'_, StateDb>,
    generation: String,
) -> Result<(), CommandError> {
    let store = db.store.as_ref().map_err(store_failed)?;
    store.dismiss_notice(generation).await.map_err(store_failed)
}

/// Sets the unusable file aside and makes an empty one, on the user's
/// choice. The next start opens it: everything built over the store at
/// launch already runs without one.
#[tauri::command]
#[specta::specta]
pub(crate) async fn state_start_empty(
    db: State<'_, StateDb>,
    recovery: State<'_, StateRecovery>,
) -> Result<(), CommandError> {
    if db.store.is_ok() || !recovery.can_start_empty {
        return Err(CommandError::new(
            ErrorCode::NotAllowed,
            "the workspace file does not need to be replaced",
        ));
    }
    let mut started = recovery.started.lock().await;
    if *started {
        return Ok(());
    }
    let folder = recovery.folder.clone();
    let choice = recovery.choice.clone().ok_or_else(|| {
        CommandError::new(
            ErrorCode::NotAllowed,
            "there is no recovery choice to apply",
        )
    })?;
    tauri::async_runtime::spawn_blocking(move || {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        // Dropped at once: the next start opens the file.
        SqliteStateStore::start_empty_for_choice(&folder, now, &choice).map(drop)
    })
    .await
    .map_err(store_failed)?
    .map_err(store_failed)?;
    *started = true;
    Ok(())
}

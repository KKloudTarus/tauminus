// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Updates (ADR 0033): the release's `latest.json`, over HTTPS, names a
//! newer version and its bundle; the bundle installs only when its
//! minisign signature checks against the key in `tauri.conf.json`, and
//! only when the user asks. Installing and restarting are two separate
//! steps: `update_install` downloads, verifies and installs without
//! restarting, and `update_restart` restarts only when the user confirms.
//! The webview reaches the updater only through these three commands.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use specta::Type;
use tauri::State;
use tauri::ipc::Channel;
use tauri_plugin_updater::{Update, UpdaterExt};

use crate::ipc::{CommandError, ErrorCode};

/// Characters of release notes shown; the release page has the rest.
const MAX_NOTES: usize = 4000;
/// Characters of a version or date shown.
const MAX_FIELD: usize = 64;
/// How long asking for `latest.json` may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);
/// How long a download may go without a byte before it is given up.
const STALL: Duration = Duration::from_secs(60);
/// How often the download is looked at for a stall.
const WATCH: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(crate) struct UpdateState {
    /// The update the user was last told of, kept for them to download and install.
    pub(crate) pending: Option<Update>,
    /// The version already installed on disk, waiting for the user to restart.
    pub(crate) ready: Option<String>,
}

/// Update workflow state shared between `update_check`, `update_install`, and `update_restart`.
#[derive(Default)]
pub(crate) struct Updates(pub(crate) Mutex<UpdateState>);

/// A newer version, as the user sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateView {
    pub(crate) version: String,
    pub(crate) current: String,
    pub(crate) date: Option<String>,
    pub(crate) notes: String,
}

/// Text from the release, which its author wrote: control characters out
/// but line ends, cut to `max` characters.
fn shown(text: &str, max: usize) -> String {
    let mut out: String = text
        .chars()
        .filter(|&c| c == '\n' || !(c.is_control() || crate::hosts::is_bidi_control(c)))
        .take(max + 1)
        .collect();
    if out.chars().count() > max {
        out.pop();
        out.push('…');
    }
    out
}

/// Whether the bundle comes from where the app's own releases are: a
/// `latest.json` someone edited cannot point the download elsewhere.
/// Debug builds may point at a local server to test with.
fn trusted_source(url: &tauri::Url) -> bool {
    cfg!(debug_assertions) || (url.scheme() == "https" && url.host_str() == Some("github.com"))
}

fn view(update: &Update) -> UpdateView {
    UpdateView {
        version: shown(&update.version, MAX_FIELD),
        current: shown(&update.current_version, MAX_FIELD),
        date: update.date.map(|d| shown(&d.to_string(), MAX_FIELD)),
        notes: shown(update.body.as_deref().unwrap_or_default(), MAX_NOTES),
    }
}

fn failed(error: &tauri_plugin_updater::Error) -> CommandError {
    let code = match error {
        tauri_plugin_updater::Error::Reqwest(err) if err.is_connect() || err.is_timeout() => {
            ErrorCode::ConnectFailed
        }
        tauri_plugin_updater::Error::Network(_) => ErrorCode::ConnectFailed,
        _ => ErrorCode::ProtocolError,
    };
    CommandError::new(code, error.to_string())
}

/// Asks the release for a newer version. `None` when this one is the
/// newest.
#[tauri::command]
#[specta::specta]
pub(crate) async fn update_check<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    updates: State<'_, Updates>,
) -> Result<Option<UpdateView>, CommandError> {
    let found = app
        .updater_builder()
        .timeout(CHECK_TIMEOUT)
        .build()
        .map_err(|e| failed(&e))?
        .check()
        .await
        .map_err(|e| failed(&e))?;
    if let Some(update) = &found
        && !trusted_source(&update.download_url)
    {
        return Err(CommandError::new(
            ErrorCode::ProtocolError,
            format!(
                "the update names a download outside the project's releases: {}",
                shown(update.download_url.as_str(), 200)
            ),
        ));
    }
    let shown = found.as_ref().map(view);
    let mut state = updates
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.pending = found;
    Ok(shown)
}

/// Downloads the update last found, checks its signature, and installs it
/// without restarting. Call [`update_restart`] once the user confirms.
#[tauri::command]
#[specta::specta]
pub(crate) async fn update_install(
    updates: State<'_, Updates>,
    on_progress: Channel<u8>,
) -> Result<(), CommandError> {
    let found = updates
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .pending
        .take();
    let Some(update) = found else {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            "no update to install: check again",
        ));
    };
    let version = update.version.clone();
    tracing::info!(version = %version, "downloading and installing an update");
    let (update, bytes) = match download(update, on_progress).await {
        Ok(result) => result,
        Err((restore, err)) => {
            if let Some(update) = restore {
                updates
                    .0
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .pending = Some(update);
            }
            return Err(err);
        }
    };
    // A `.deb` or `.rpm` waits on a password dialog: off the async workers.
    let install_result = tauri::async_runtime::spawn_blocking(move || {
        let outcome = update.install(bytes);
        (update, outcome)
    })
    .await
    .map_err(|e| CommandError::new(ErrorCode::Internal, e.to_string()))?;
    match install_result {
        (_update, Ok(())) => {
            updates
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .ready = Some(version);
            Ok(())
        }
        (update, Err(e)) => {
            updates
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending = Some(update);
            Err(failed(&e))
        }
    }
}

/// Restarts the app into the update installed by [`update_install`].
/// Refuses to restart when no update is waiting in Ready to restart.
#[tauri::command]
#[specta::specta]
pub(crate) fn update_restart<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    updates: State<'_, Updates>,
) -> Result<(), CommandError> {
    let ready = updates
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .ready
        .take();
    let Some(version) = ready else {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            "no update is ready to restart",
        ));
    };
    tracing::info!(version = %version, "restarting into installed update");
    app.restart();
}

/// Downloads `update`, telling `progress` each whole percent; given up
/// once no byte has come for [`STALL`], however long the whole takes.
async fn download(
    update: Update,
    progress: Channel<u8>,
) -> Result<(Update, Vec<u8>), (Option<Update>, CommandError)> {
    let started = Instant::now();
    let elapsed = |at: Instant| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX);
    // Milliseconds after `started` that the last bytes came.
    let last = Arc::new(AtomicU64::new(0));
    let seen = Arc::clone(&last);
    let task = tauri::async_runtime::spawn(async move {
        let (mut got, mut told) = (0u64, 0u8);
        // The signature is checked on these bytes, and these bytes install.
        let bytes = update
            .download(
                |chunk, total| {
                    seen.store(elapsed(started), Ordering::Relaxed);
                    got += chunk as u64;
                    if let Some(total) = total.filter(|t| *t > 0) {
                        let percent = u8::try_from((got * 100 / total).min(100)).unwrap_or(100);
                        if percent > told {
                            told = percent;
                            let _ = progress.send(percent);
                        }
                    }
                },
                || {},
            )
            .await;
        match bytes {
            Ok(bytes) => Ok((update, bytes)),
            Err(err) => Err((update, err)),
        }
    });
    let mut task = task;
    loop {
        // Back as soon as the download ends; between, a look for a stall.
        if let Ok(joined) = tokio::time::timeout(WATCH, &mut task).await {
            return match joined {
                Ok(Ok(ok)) => Ok(ok),
                Ok(Err((update, err))) => Err((Some(update), failed(&err))),
                Err(err) => Err((
                    None,
                    CommandError::new(ErrorCode::Internal, err.to_string()),
                )),
            };
        }
        let quiet = elapsed(started).saturating_sub(last.load(Ordering::Relaxed));
        if quiet > u64::try_from(STALL.as_millis()).unwrap_or(u64::MAX) {
            task.abort();
            return Err((
                None,
                CommandError::new(
                    ErrorCode::ConnectFailed,
                    format!("the download stopped: no data for {} s", STALL.as_secs()),
                ),
            ));
        }
    }
}

#[cfg(test)]
mod tests;

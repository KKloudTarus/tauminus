// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Updates (ADR 0033): the release's `latest.json`, over HTTPS, names a
//! newer version and its bundle; the bundle installs only when its
//! minisign signature checks against the key in `tauri.conf.json`, and
//! only when the user asks. Installing and restarting are two separate
//! steps: `update_install` downloads and verifies the bundle (installing on
//! macOS/Linux without restarting, and staging on Windows so the Windows
//! installer cannot exit the running app before confirmation), and
//! `update_restart` launches the staged installer or restarts only when the
//! user confirms. The webview reaches the updater only through these
//! commands.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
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
/// On Windows, `Update::install` launches the NSIS/MSI installer and exits the
/// running process immediately. Stage the verified bytes until `update_restart`
/// so Download and Later never interrupt running sessions.
const STAGE_INSTALL_UNTIL_RESTART: bool = cfg!(target_os = "windows");

/// An update that has finished downloading and signature verification, waiting
/// for the user to confirm restart.
pub(crate) enum ReadyUpdate {
    /// Already installed on disk (macOS/Linux); ready for `app.restart()`.
    Installed { version: String },
    /// Verified bundle staged in memory (Windows); `update.install(bytes)` runs
    /// only when the user clicks Restart now.
    Staged { update: Update, bytes: Vec<u8> },
}

#[derive(Default)]
pub(crate) struct UpdateState {
    /// The update the user was last told of, kept for them to download and install.
    pub(crate) pending: Option<Update>,
    /// The update waiting in Ready to restart.
    pub(crate) ready: Option<ReadyUpdate>,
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

/// Answer to `update_check`: always carries the running app's version, plus the
/// newer release when one is available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UpdateCheckView {
    pub(crate) current: String,
    pub(crate) update: Option<UpdateView>,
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

/// Returns the running application's version string.
#[tauri::command]
#[specta::specta]
pub(crate) fn update_version<R: tauri::Runtime>(app: tauri::AppHandle<R>) -> String {
    shown(&app.package_info().version.to_string(), MAX_FIELD)
}

/// Asks the release for a newer version. `update` is `None` when this one is
/// the newest; `current` is always the running app's version.
#[tauri::command]
#[specta::specta]
pub(crate) async fn update_check<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    updates: State<'_, Updates>,
) -> Result<UpdateCheckView, CommandError> {
    let current = shown(&app.package_info().version.to_string(), MAX_FIELD);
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
    let shown_update = found.as_ref().map(view);
    let mut state = updates
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    state.pending = found;
    Ok(UpdateCheckView {
        current,
        update: shown_update,
    })
}

/// Downloads the update last found, verifies its signature, and prepares it
/// for restart without restarting the app. Call [`update_restart`] once the
/// user confirms the restart impact list.
#[tauri::command]
#[specta::specta]
pub(crate) async fn update_install(
    updates: State<'_, Updates>,
    on_progress: Channel<u8>,
) -> Result<(), CommandError> {
    install_with_options(
        &updates,
        on_progress,
        STALL,
        WATCH,
        STAGE_INSTALL_UNTIL_RESTART,
    )
    .await
}

pub(crate) async fn install_with_options(
    updates: &Updates,
    on_progress: Channel<u8>,
    stall: Duration,
    watch: Duration,
    stage_until_restart: bool,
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
    tracing::info!(version = %version, stage_until_restart, "downloading and preparing an update");
    let (update, bytes) = match download_with_timeouts(update, on_progress, stall, watch).await {
        Ok(result) => result,
        Err((restore, err)) => {
            updates
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending = Some(restore);
            return Err(err);
        }
    };
    if stage_until_restart {
        updates
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ready = Some(ReadyUpdate::Staged { update, bytes });
        return Ok(());
    }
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
                .ready = Some(ReadyUpdate::Installed { version });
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

/// Restarts the app into the update prepared by [`update_install`].
/// On Windows, launches the staged verified installer here rather than during
/// download. Refuses to restart when no update is waiting in Ready to restart.
#[tauri::command]
#[specta::specta]
pub(crate) async fn update_restart<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    updates: State<'_, Updates>,
) -> Result<(), CommandError> {
    let ready = updates
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .ready
        .take();
    let Some(ready) = ready else {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            "no update is ready to restart",
        ));
    };
    match ready {
        ReadyUpdate::Installed { version } => {
            tracing::info!(version = %version, "restarting into installed update");
            app.restart();
        }
        ReadyUpdate::Staged { update, bytes } => {
            let version = update.version.clone();
            tracing::info!(version = %version, "installing staged update and restarting");
            let install_result = tauri::async_runtime::spawn_blocking(move || {
                let outcome = update.install(&bytes);
                (update, bytes, outcome)
            })
            .await
            .map_err(|e| CommandError::new(ErrorCode::Internal, e.to_string()))?;
            match install_result {
                (_update, _bytes, Ok(())) => {
                    app.restart();
                }
                (update, bytes, Err(e)) => {
                    updates
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .ready = Some(ReadyUpdate::Staged { update, bytes });
                    Err(failed(&e))
                }
            }
        }
    }
}

/// Downloads `update`, telling `progress` each whole percent; given up
/// once no byte has come for `stall`, however long the whole takes.
/// Always returns `update` on failure so the caller can preserve it for Retry.
async fn download_with_timeouts(
    update: Update,
    progress: Channel<u8>,
    stall: Duration,
    watch: Duration,
) -> Result<(Update, Vec<u8>), (Update, CommandError)> {
    let started = Instant::now();
    let elapsed = |at: Instant| u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX);
    // Milliseconds after `started` that the last bytes came.
    let last = AtomicU64::new(0);
    let stall_ms = u64::try_from(stall.as_millis()).unwrap_or(u64::MAX);

    let outcome = {
        let mut got = 0u64;
        let mut told = 0u8;
        let download_fut = update.download(
            |chunk, total| {
                last.store(elapsed(started), Ordering::Relaxed);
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
        );
        let watchdog = async {
            loop {
                tokio::time::sleep(watch).await;
                let quiet = elapsed(started).saturating_sub(last.load(Ordering::Relaxed));
                if quiet > stall_ms {
                    return CommandError::new(
                        ErrorCode::ConnectFailed,
                        format!("the download stopped: no data for {} s", stall.as_secs()),
                    );
                }
            }
        };
        tokio::select! {
            res = download_fut => res.map_err(|e| failed(&e)),
            err = watchdog => Err(err),
        }
    };

    match outcome {
        Ok(bytes) => Ok((update, bytes)),
        Err(err) => Err((update, err)),
    }
}

#[cfg(test)]
async fn download(
    update: Update,
    progress: Channel<u8>,
) -> Result<(Update, Vec<u8>), (Update, CommandError)> {
    download_with_timeouts(update, progress, STALL, WATCH).await
}

#[cfg(test)]
mod tests;

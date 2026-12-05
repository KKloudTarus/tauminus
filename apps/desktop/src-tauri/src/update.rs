// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Updates (ADR 0033): the release's `latest.json`, over HTTPS, names a
//! newer version and its bundle; the bundle installs only when its
//! minisign signature checks against the key in `tauri.conf.json`, and
//! only when the user asks. Installing and restarting are two separate
//! steps: `update_install` downloads and verifies the bundle (installing on
//! macOS/Linux without restarting, and persisting a staged verified bundle
//! on Windows so the Windows installer cannot exit the running app before
//! confirmation), `update_postpone` marks a staged bundle to be applied on
//! the next start (reverified offline before launch), and `update_restart`
//! launches the staged installer or restarts only when the user confirms.
//! The webview reaches the updater only through these commands.

use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use minisign_verify::{PublicKey, Signature};
use serde::{Deserialize, Serialize};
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
/// (or next start after `update_postpone`) so Download and Later never
/// interrupt running sessions.
const STAGE_INSTALL_UNTIL_RESTART: bool = cfg!(target_os = "windows");

const STAGED_MANIFEST_FILE: &str = "staged.json";
const STAGED_BUNDLE_FILE: &str = "staged.bin";

/// Persisted metadata needed to reverify and apply a postponed staged update
/// offline on the next launch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct StagedManifest {
    pub(crate) version: String,
    pub(crate) current_version: String,
    pub(crate) target: String,
    pub(crate) signature: String,
    pub(crate) download_url: String,
    pub(crate) postponed: bool,
}

/// Result of inspecting the staging directory on startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PostponedOutcome {
    /// No postponed update was waiting on disk.
    None,
    /// The running app is already at or newer than the staged version; cleaned up.
    AlreadyInstalled,
    /// The staged bundle failed offline reverification; cleaned up without running.
    Rejected(String),
    /// The staged bundle was reverified offline and handed to the installer.
    Applied(String),
}

/// An update that has finished downloading and signature verification, waiting
/// for the user to confirm restart or postpone to the next start.
pub(crate) enum ReadyUpdate {
    /// Already installed on disk (macOS/Linux); ready for `app.restart()`.
    Installed { version: String },
    /// Verified bundle staged (Windows); `update.install(bytes)` runs only
    /// when the user clicks Restart now, or on the next start if postponed.
    Staged {
        update: Update,
        bytes: Vec<u8>,
        manifest: StagedManifest,
    },
}

#[derive(Default)]
pub(crate) struct UpdateState {
    /// Directory where staged updates are persisted across restarts.
    pub(crate) staging_dir: Option<PathBuf>,
    /// The update the user was last told of, kept for them to download and install.
    pub(crate) pending: Option<Update>,
    /// The update waiting in Ready to restart.
    pub(crate) ready: Option<ReadyUpdate>,
}

/// Update workflow state shared between `update_check`, `update_install`,
/// `update_postpone`, and `update_restart`.
#[derive(Default)]
pub(crate) struct Updates(pub(crate) Mutex<UpdateState>);

impl Updates {
    /// Configures the directory where staged updates are persisted on disk.
    pub(crate) fn set_staging_dir(&self, dir: PathBuf) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .staging_dir = Some(dir);
    }
}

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

fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, path)
}

fn persist_staged_files(
    dir: &Path,
    manifest: &StagedManifest,
    bytes: &[u8],
) -> Result<(), CommandError> {
    let bundle_path = dir.join(STAGED_BUNDLE_FILE);
    let manifest_path = dir.join(STAGED_MANIFEST_FILE);
    let manifest_bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| CommandError::new(ErrorCode::StoreFailed, e.to_string()))?;
    write_atomic(&bundle_path, bytes)
        .map_err(|e| CommandError::new(ErrorCode::StoreFailed, e.to_string()))?;
    write_atomic(&manifest_path, &manifest_bytes)
        .map_err(|e| CommandError::new(ErrorCode::StoreFailed, e.to_string()))?;
    Ok(())
}

fn persist_manifest_only(dir: &Path, manifest: &StagedManifest) -> Result<(), CommandError> {
    let manifest_path = dir.join(STAGED_MANIFEST_FILE);
    let manifest_bytes = serde_json::to_vec_pretty(manifest)
        .map_err(|e| CommandError::new(ErrorCode::StoreFailed, e.to_string()))?;
    write_atomic(&manifest_path, &manifest_bytes)
        .map_err(|e| CommandError::new(ErrorCode::StoreFailed, e.to_string()))?;
    Ok(())
}

fn clear_staged_files(dir: &Path) {
    let _ = std::fs::remove_file(dir.join(STAGED_MANIFEST_FILE));
    let _ = std::fs::remove_file(dir.join(STAGED_BUNDLE_FILE));
}

fn signed_version(trusted_comment: &str) -> Option<&str> {
    trusted_comment
        .split('\t')
        .flat_map(str::split_whitespace)
        .find_map(|token| token.strip_prefix("version:"))
        .filter(|v| !v.is_empty())
}

/// Offline minisign + signed-version verification matching `tauri-plugin-updater`
/// with `requireSignedVersion = true` (ADR 0033).
pub(crate) fn verify_staged_bundle(
    bytes: &[u8],
    signature_b64: &str,
    pubkey_b64: &str,
    expected_version: &str,
) -> Result<(), String> {
    let pubkey_raw = BASE64
        .decode(pubkey_b64.trim())
        .map_err(|e| format!("invalid updater public key: {e}"))?;
    let pubkey_text =
        String::from_utf8(pubkey_raw).map_err(|e| format!("invalid updater public key: {e}"))?;
    let public_key =
        PublicKey::decode(&pubkey_text).map_err(|e| format!("invalid updater public key: {e}"))?;

    let sig_raw = BASE64
        .decode(signature_b64.trim())
        .map_err(|e| format!("invalid staged signature: {e}"))?;
    let sig_text =
        String::from_utf8(sig_raw).map_err(|e| format!("invalid staged signature: {e}"))?;
    let signature =
        Signature::decode(&sig_text).map_err(|e| format!("invalid staged signature: {e}"))?;

    public_key
        .verify(bytes, &signature, true)
        .map_err(|e| format!("staged bundle signature verification failed: {e}"))?;

    let Some(signed) = signed_version(signature.trusted_comment()) else {
        return Err("staged bundle signature does not specify the version".to_owned());
    };
    if signed != expected_version {
        return Err(format!(
            "staged bundle was signed for version {signed}, not {expected_version}"
        ));
    }
    Ok(())
}

fn parse_version_core(version: &str) -> Option<(u64, u64, u64, bool)> {
    let trimmed = version.trim().trim_start_matches('v');
    let (core, has_pre) = match trimmed.split_once('-') {
        Some((c, _)) => (c, true),
        None => (trimmed.split_once('+').map_or(trimmed, |(c, _)| c), false),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    Some((major, minor, patch, !has_pre))
}

fn is_newer_version(candidate: &str, running: &str) -> bool {
    match (parse_version_core(candidate), parse_version_core(running)) {
        (Some(next), Some(curr)) => next > curr,
        _ => candidate.trim() != running.trim(),
    }
}

/// Checks `staging_dir` for a postponed update on startup, reverifies its
/// signature and version offline, cleans up the staging files, and hands the
/// verified bytes to `apply_fn`.
pub(crate) fn apply_postponed_from_dir<F>(
    staging_dir: &Path,
    running_version: &str,
    pubkey_b64: &str,
    apply_fn: F,
) -> PostponedOutcome
where
    F: FnOnce(&StagedManifest, &[u8]) -> Result<(), String>,
{
    let manifest_path = staging_dir.join(STAGED_MANIFEST_FILE);
    let bundle_path = staging_dir.join(STAGED_BUNDLE_FILE);
    let Ok(manifest_raw) = std::fs::read(&manifest_path) else {
        return PostponedOutcome::None;
    };
    let Ok(manifest) = serde_json::from_slice::<StagedManifest>(&manifest_raw) else {
        clear_staged_files(staging_dir);
        return PostponedOutcome::Rejected("staged update manifest is corrupt".to_owned());
    };
    if !manifest.postponed {
        clear_staged_files(staging_dir);
        return PostponedOutcome::None;
    }
    if !is_newer_version(&manifest.version, running_version) {
        clear_staged_files(staging_dir);
        return PostponedOutcome::AlreadyInstalled;
    }
    let Ok(bytes) = std::fs::read(&bundle_path) else {
        clear_staged_files(staging_dir);
        return PostponedOutcome::Rejected("staged update bundle is missing".to_owned());
    };
    if let Err(reason) =
        verify_staged_bundle(&bytes, &manifest.signature, pubkey_b64, &manifest.version)
    {
        tracing::warn!(%reason, version = %manifest.version, "refusing tampered postponed update");
        clear_staged_files(staging_dir);
        return PostponedOutcome::Rejected(reason);
    }
    // Clear staged files before launching so a failed or interrupted installer
    // never traps the user in a startup loop.
    clear_staged_files(staging_dir);
    match apply_fn(&manifest, &bytes) {
        Ok(()) => PostponedOutcome::Applied(manifest.version),
        Err(reason) => {
            tracing::warn!(%reason, version = %manifest.version, "could not apply postponed update");
            PostponedOutcome::Rejected(reason)
        }
    }
}

/// Applies a postponed Windows update at startup before opening the main window.
pub(crate) fn apply_postponed_on_startup<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    staging_dir: &Path,
) -> PostponedOutcome {
    let Some(pubkey) = app
        .config()
        .plugins
        .0
        .get("updater")
        .and_then(|v| v.get("pubkey"))
        .and_then(|v| v.as_str())
    else {
        return PostponedOutcome::None;
    };
    let running = app.package_info().version.to_string();
    apply_postponed_from_dir(staging_dir, &running, pubkey, launch_postponed_installer)
}

#[cfg(windows)]
fn launch_postponed_installer(manifest: &StagedManifest, bytes: &[u8]) -> Result<(), String> {
    let is_msi = manifest.download_url.to_ascii_lowercase().ends_with(".msi");
    let ext = if is_msi { "msi" } else { "exe" };
    let temp_path = std::env::temp_dir().join(format!(
        "tauminus-update-{}-{}.{ext}",
        manifest.version,
        std::process::id()
    ));
    std::fs::write(&temp_path, bytes)
        .map_err(|e| format!("failed to write staged installer: {e}"))?;
    let mut cmd = if is_msi {
        let mut c = std::process::Command::new("msiexec.exe");
        c.arg("/i").arg(&temp_path).arg("/passive");
        c
    } else {
        let mut c = std::process::Command::new(&temp_path);
        c.arg("/P").arg("/UPDATE");
        c
    };
    cmd.spawn()
        .map_err(|e| format!("failed to launch staged installer: {e}"))?;
    tracing::info!(version = %manifest.version, "launched postponed update installer; exiting");
    std::process::exit(0);
}

#[cfg(not(windows))]
fn launch_postponed_installer(_manifest: &StagedManifest, _bytes: &[u8]) -> Result<(), String> {
    // macOS and Linux install directly to disk during `update_install` without
    // restarting, so postponed updates take effect automatically on next start.
    Ok(())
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
/// user confirms the restart impact list, or [`update_postpone`] for Later.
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
    let (found, staging_dir) = {
        let mut state = updates
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.pending.take(), state.staging_dir.clone())
    };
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
        let manifest = StagedManifest {
            version: update.version.clone(),
            current_version: update.current_version.clone(),
            target: update.target.clone(),
            signature: update.signature.clone(),
            download_url: update.download_url.to_string(),
            postponed: false,
        };
        if let Some(dir) = &staging_dir
            && let Err(err) = persist_staged_files(dir, &manifest, &bytes)
        {
            updates
                .0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .pending = Some(update);
            return Err(err);
        }
        updates
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ready = Some(ReadyUpdate::Staged {
            update,
            bytes,
            manifest,
        });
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

/// Marks the prepared update to be applied on the next start (Later).
/// Persists the postponed flag alongside the staged bundle so quitting and
/// reopening offline still applies the verified update.
#[tauri::command]
#[specta::specta]
pub(crate) fn update_postpone(updates: State<'_, Updates>) -> Result<(), CommandError> {
    postpone_ready(&updates)
}

pub(crate) fn postpone_ready(updates: &Updates) -> Result<(), CommandError> {
    let mut state = updates
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let staging_dir = state.staging_dir.clone();
    match &mut state.ready {
        None => Err(CommandError::new(
            ErrorCode::NotFound,
            "no update is ready to postpone",
        )),
        Some(ReadyUpdate::Installed { .. }) => Ok(()),
        Some(ReadyUpdate::Staged { manifest, .. }) => {
            manifest.postponed = true;
            if let Some(dir) = &staging_dir {
                persist_manifest_only(dir, manifest)?;
            }
            Ok(())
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
    let (ready, staging_dir) = {
        let mut state = updates
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (state.ready.take(), state.staging_dir.clone())
    };
    let Some(ready) = ready else {
        return Err(CommandError::new(
            ErrorCode::NotFound,
            "no update is ready to restart",
        ));
    };
    if let Some(dir) = &staging_dir {
        clear_staged_files(dir);
    }
    match ready {
        ReadyUpdate::Installed { version } => {
            tracing::info!(version = %version, "restarting into installed update");
            app.restart();
        }
        ReadyUpdate::Staged {
            update,
            bytes,
            manifest,
        } => {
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
                    if let Some(dir) = &staging_dir {
                        let _ = persist_staged_files(dir, &manifest, &bytes);
                    }
                    updates
                        .0
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .ready = Some(ReadyUpdate::Staged {
                        update,
                        bytes,
                        manifest,
                    });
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

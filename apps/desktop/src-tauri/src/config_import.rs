// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! `~/.ssh/config` in Add host (spec 4.4-R2): the config is read once and
//! shown with what an import would do to each alias; the user chooses some,
//! and the import takes those from the reading they saw, checked again
//! against the hosts as saved then. Reading runs `ssh -G`, which connects
//! nowhere, and an import only saves (spec 20-R5).

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use specta::Type;
use tauminus_app::ports::{ConfigHost, SshConfigSource};
use tauminus_app::{ConfigState, HostBook, HostBookError};
use tauminus_domain::MAX_HOSTS;
use tauri::State;

use crate::hosts::{Hosts, ImportResult, SshConfig, import_result, is_bidi_control};
use crate::ipc::{CommandError, ErrorCode};

/// The longest alias, user or address shown, and the longest path or reason.
const MAX_NAME: usize = 255;
const MAX_TEXT: usize = 512;

/// The reading of `~/.ssh/config` the user last saw.
#[derive(Default)]
pub(crate) struct ConfigImport {
    next: AtomicU32,
    pending: Mutex<Option<(u32, Arc<Vec<ConfigHost>>)>>,
    /// One reading at a time: each runs `ssh -G` for every alias.
    reading: AtomicBool,
}

/// Clears [`ConfigImport::reading`] however the reading ends.
struct Reading<'a>(&'a AtomicBool);

impl Drop for Reading<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// One alias of the config, as the user chooses it.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshConfigHost {
    pub(crate) alias: String,
    pub(crate) user: Option<String>,
    /// `HostName`, or the alias when none is set.
    pub(crate) address: String,
    pub(crate) port: u16,
    /// The first `IdentityFile` the config names; none when OpenSSH's own
    /// defaults apply.
    pub(crate) identity_file: Option<String>,
    /// How many more it names.
    pub(crate) more_identity_files: u32,
    pub(crate) state: SshConfigState,
}

/// What importing an alias would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum SshConfigState {
    /// No saved host repeats it.
    New,
    /// A saved host has its name or connects the same way: `label`.
    Added { label: String },
    /// It cannot be saved, and why.
    Problem { reason: String },
}

/// The config as read, for the user to choose from by `token`.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshConfigPreview {
    pub(crate) token: u32,
    /// The first 10 000 aliases, in the config's order.
    pub(crate) hosts: Vec<SshConfigHost>,
    /// How many aliases the config names in all.
    pub(crate) total: u32,
}

/// What an import did, and the same reading shown again after it.
#[derive(Debug, Clone, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SshConfigImported {
    pub(crate) result: ImportResult,
    pub(crate) preview: SshConfigPreview,
}

/// Reads `~/.ssh/config` and shows what importing each alias would do.
/// Nothing is saved.
#[tauri::command]
#[specta::specta]
pub(crate) async fn ssh_config_preview(
    import: State<'_, ConfigImport>,
    hosts: State<'_, Hosts>,
    config: State<'_, SshConfig>,
) -> Result<SshConfigPreview, CommandError> {
    let config = config.0.as_ref().ok_or_else(|| {
        CommandError::new(
            ErrorCode::Unavailable,
            "no home directory to read ~/.ssh/config from",
        )
    })?;
    preview(&import, hosts.book()?, config).await
}

/// Imports the aliases at `chosen`, positions in the preview `token`
/// showed, into the "SSH config" group. An alias a saved host now repeats
/// is skipped and reported.
#[tauri::command]
#[specta::specta]
pub(crate) async fn hosts_import_ssh_config_chosen(
    import: State<'_, ConfigImport>,
    hosts: State<'_, Hosts>,
    token: u32,
    chosen: Vec<u32>,
) -> Result<SshConfigImported, CommandError> {
    import_chosen(&import, hosts.book()?, token, chosen).await
}

pub(crate) async fn preview(
    import: &ConfigImport,
    book: &HostBook,
    source: &dyn SshConfigSource,
) -> Result<SshConfigPreview, CommandError> {
    if import.reading.swap(true, Ordering::AcqRel) {
        return Err(CommandError::new(
            ErrorCode::Busy,
            "~/.ssh/config is being read already",
        ));
    }
    let _reading = Reading(&import.reading);
    let entries = source
        .hosts()
        .await
        .map_err(|error| HostBookError::Config {
            what: source.what().to_owned(),
            error,
        })?;
    let entries = Arc::new(entries);
    let token = import.next.fetch_add(1, Ordering::Relaxed);
    let shown = shown(token, book, &entries).await;
    *import
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((token, entries));
    Ok(shown)
}

pub(crate) async fn import_chosen(
    import: &ConfigImport,
    book: &HostBook,
    token: u32,
    mut chosen: Vec<u32>,
) -> Result<SshConfigImported, CommandError> {
    if chosen.len() > MAX_HOSTS {
        return Err(CommandError::new(
            ErrorCode::InvalidArgument,
            format!("at most {MAX_HOSTS} hosts are imported at once"),
        ));
    }
    let entries = import
        .pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .as_ref()
        .filter(|(shown, _)| *shown == token)
        .map(|(_, entries)| Arc::clone(entries))
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::NotFound,
                "that list is gone: read ~/.ssh/config again",
            )
        })?;
    let shown = entries.len().min(MAX_HOSTS);
    chosen.sort_unstable();
    chosen.dedup();
    let picked = chosen
        .iter()
        .map(|&at| {
            usize::try_from(at)
                .ok()
                .filter(|&at| at < shown)
                .and_then(|at| entries.get(at).cloned())
                .ok_or_else(|| {
                    CommandError::new(
                        ErrorCode::InvalidArgument,
                        format!("no alias {at} in the list shown"),
                    )
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    let (report, inventory) = book
        .import_entries(tauminus_app::IMPORT_GROUP, picked)
        .await
        .map_err(CommandError::from)?;
    Ok(SshConfigImported {
        result: import_result(report, &inventory),
        preview: self::shown(token, book, &entries).await,
    })
}

/// The first [`MAX_HOSTS`] of `entries`, each with what importing it would
/// do now.
async fn shown(token: u32, book: &HostBook, entries: &[ConfigHost]) -> SshConfigPreview {
    let listed = &entries[..entries.len().min(MAX_HOSTS)];
    let states = book.config_states(listed).await;
    let hosts = listed
        .iter()
        .zip(states)
        .map(|(entry, state)| SshConfigHost {
            alias: printable(&entry.alias, MAX_NAME),
            user: entry.user.as_deref().map(|u| printable(u, MAX_NAME)),
            address: printable(&entry.hostname, MAX_NAME),
            port: entry.port.unwrap_or(22),
            identity_file: entry
                .identity_files
                .first()
                .map(|path| printable(&path.to_string_lossy(), MAX_TEXT)),
            more_identity_files: u32::try_from(entry.identity_files.len().saturating_sub(1))
                .unwrap_or(u32::MAX),
            state: match state {
                ConfigState::New => SshConfigState::New,
                ConfigState::Added(label) => SshConfigState::Added { label },
                ConfigState::Problem(reason) => SshConfigState::Problem {
                    reason: printable(&reason, MAX_TEXT),
                },
            },
        })
        .collect();
    SshConfigPreview {
        token,
        hosts,
        total: u32::try_from(entries.len()).unwrap_or(u32::MAX),
    }
}

/// `text` without control or reordering characters, cut to `max`
/// characters: a config may hold any text.
fn printable(text: &str, max: usize) -> String {
    let mut shown: String = text
        .chars()
        .filter(|c| !c.is_control() && !is_bidi_control(*c))
        .take(max)
        .collect();
    if text.chars().count() > max {
        shown.push('…');
    }
    shown
}

#[cfg(test)]
mod tests;

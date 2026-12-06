// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The guard helper that is already on a saved host: verified, then its hook
//! journal streamed (ADR 0037, ADR 0045).
//!
//! Installing the helper is a user action of its own (ADR 0045, "Installing
//! and checking the version") and is not here. This module only uses a helper
//! that an install put in the one place the ADR names, and only after it
//! checked it:
//!
//! - **Where.** `<home>/.local/share/tauminus/guard/<version>/tauminus-guard`,
//!   with `<home>` read by SFTP `realpath` and `<version>` the helper version
//!   this app is built with. Nothing is looked up on a `PATH` (`command -v`
//!   would find what a project folder puts there), and `~` is never expanded:
//!   the path is absolute and passes [`is_plain_path`], or no helper is known.
//! - **What it is.** An SFTP `lstat` says a regular file of the account, with
//!   no group or other write bit and an owner execute bit. Then `<path>
//!   version` is run on the same authorized link, and its one line must be
//!   `tauminus-guard <version> protocol <n>` with both equal to this app's.
//!   Anything else, a missing file, another version or another protocol,
//!   means no helper: it is neither run nor planned.
//! - **When.** Over the link the saved host already has open and authorized.
//!   Nothing here logs in or prompts ([`SshHosts::agent_link`]).
//!
//! The verdict is kept per host with the connection it was made over and the
//! host's admission epoch, so a reconnect or an edit of the host asks again. A
//! helper found is trusted until then, and its file is checked by `lstat`
//! again at each journal open; "none" is asked again after
//! [`NO_HELPER_TTL`], since an install may have happened. One probe runs per
//! host at a time, bounded by [`PROBE_TIMEOUT`] and a 1 KiB output cap.
//!
//! The journal stream is `<path> journal [--generation <n> --offset <n>]` on
//! one exec channel with no PTY, whose stdin stays open: the helper stops when
//! it closes. One stream per host. It reads only when the reader asks for the
//! next bytes, so a full channel holds back the exec channel and never a hook.
//! It ends when the link is lost, the host is disabled or its sign-in changes.

use super::{
    AgentLink, ExecError, ExecRequest, HostId, Instant, OpenClass, PROBE_TIMEOUT, SshHosts,
    run_exec_command, snapshot_env,
};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

use tauminus_domain::HostRef;
use tauminus_domain::agent_journal::{
    HELPER_FILE, HELPER_FOLDER, HELPER_PROTOCOL, HELPER_VERSION, Position,
};
use tauminus_domain::agent_launch::is_plain_path;

use crate::ports::{
    AgentEventSource, BoxFuture, EntryKind, EventSourceError, HelperLocator, JournalStream,
    RemoteMetadata, SshConnection, TerminalEvent, TerminalStream,
};

/// How long "no usable helper" holds before the host is asked again.
const NO_HELPER_TTL: Duration = Duration::from_secs(60);
/// The version line is short.
const VERSION_OUTPUT: usize = 1024;

/// A helper found on a host: where it is, and the file as it was checked.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    path: String,
    uid: u32,
    mode: u32,
    len: u64,
}

/// A verdict that still holds: the helper found, or "none" that is not stale.
struct Known(Option<Found>);

/// What one probe of a host said, and what it was made over.
struct Verdict {
    connection: Weak<dyn SshConnection>,
    epoch: u64,
    at: Instant,
    found: Option<Found>,
}

/// The helper state of the saved hosts: verdicts, the probe gate of each host
/// and the hosts that have a journal stream open.
#[derive(Default)]
pub(super) struct Helpers {
    verdicts: Mutex<HashMap<HostId, Verdict>>,
    gates: Mutex<HashMap<HostId, Arc<tokio::sync::Mutex<()>>>>,
    streams: Arc<Mutex<HashSet<HostId>>>,
}

impl Helpers {
    fn gate(&self, host: &HostId) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.gates
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .entry(host.clone())
                .or_default(),
        )
    }

    /// The verdict that still holds for this connection and epoch, if any:
    /// `Some(None)` is a "no helper" that is not stale.
    fn current(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        epoch: u64,
    ) -> Option<Known> {
        let verdicts = self.verdicts.lock().unwrap_or_else(PoisonError::into_inner);
        let verdict = verdicts.get(host)?;
        let same = verdict
            .connection
            .upgrade()
            .is_some_and(|known| super::same_connection(&known, connection));
        let fresh = verdict.found.is_some() || verdict.at.elapsed() < NO_HELPER_TTL;
        (same && verdict.epoch == epoch && fresh).then(|| Known(verdict.found.clone()))
    }

    fn store(
        &self,
        host: &HostId,
        connection: &Arc<dyn SshConnection>,
        epoch: u64,
        found: Option<Found>,
    ) {
        self.verdicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(
                host.clone(),
                Verdict {
                    connection: Arc::downgrade(connection),
                    epoch,
                    at: Instant::now(),
                    found,
                },
            );
    }

    fn forget(&self, host: &HostId) {
        self.verdicts
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(host);
    }
}

/// Whether the file's attributes are those of a helper this account may run: a
/// regular file of the account, with no group or other write bit and an owner
/// execute bit, and not empty. O(1).
fn trusted(meta: &RemoteMetadata, uid: u32) -> Option<Found> {
    let mode = meta.mode?;
    let len = meta.len?;
    (meta.kind == EntryKind::File
        && meta.owner == Some(uid)
        && mode & 0o022 == 0
        && mode & 0o100 != 0
        && len > 0)
        .then_some(Found {
            path: String::new(),
            uid,
            mode,
            len,
        })
}

/// The line `tauminus-guard version` prints, as this app expects it.
fn expected_version_line() -> String {
    format!("tauminus-guard {HELPER_VERSION} protocol {HELPER_PROTOCOL}\n")
}

impl SshHosts {
    /// The verified helper on the host `link` reaches, from the verdict kept
    /// for this connection and epoch or from one probe. At most one probe runs
    /// for a host at a time: a second caller waits and reads its verdict.
    async fn verified_helper(&self, link: &AgentLink) -> Option<Found> {
        let epoch = *link.mode.borrow();
        let gate = self.helpers.gate(&link.host);
        let _one_probe = gate.lock().await;
        if let Some(Known(known)) = self.helpers.current(&link.host, &link.connection, epoch) {
            return known;
        }
        let found = tokio::time::timeout(PROBE_TIMEOUT, self.probe_helper(link))
            .await
            .unwrap_or(None);
        self.helpers
            .store(&link.host, &link.connection, epoch, found.clone());
        found
    }

    /// Looks for the helper in the one place the ADR names and checks it. Reads
    /// the host and runs only `<path> version`. A failure of any step is no
    /// helper.
    async fn probe_helper(&self, link: &AgentLink) -> Option<Found> {
        let channels = self.exec_channels(&link.host, &link.connection);
        let (sftp, env) = snapshot_env(&channels, &link.connection).await.ok()?;
        // The home folder as the server's own `realpath` gives it, which is also
        // how an install found the path to put the helper at (ADR 0045), and not
        // what `$HOME` says: a link in it is resolved, so the path names a real
        // folder of the account. `$HOME` is used for the uid only.
        let home = sftp.canonicalize(".").await.ok()?;
        let path = helper_path(&home)?;
        let meta = sftp.snapshot_metadata(&path).await.ok()??;
        let found = Found {
            path: path.clone(),
            ..trusted(&meta, env.uid)?
        };
        let request =
            ExecRequest::new(vec![path, "version".into()]).limited(VERSION_OUTPUT, PROBE_TIMEOUT);
        let command = super::remote_command(&request).ok()?;
        let output = run_exec_command(
            &channels,
            OpenClass::Regular,
            &link.connection,
            &command,
            &request,
            None,
            None,
        )
        .await
        .ok()?;
        (output.code == Some(0)
            && !output.truncated
            && output.stdout == expected_version_line().as_bytes())
        .then_some(found)
    }

    /// Checks again, right before it is run, that the file is the one that was
    /// verified: the same owner, mode and size. The host may have changed it
    /// since the version was read. A difference forgets the verdict.
    async fn still_the_same(&self, link: &AgentLink, found: &Found) -> bool {
        let channels = self.exec_channels(&link.host, &link.connection);
        let same = async {
            let sftp = super::open_sftp(&channels.opens, OpenClass::Regular, &link.connection)
                .await
                .ok()?;
            let meta = sftp.snapshot_metadata(&found.path).await.ok()??;
            let now = Found {
                path: found.path.clone(),
                ..trusted(&meta, found.uid)?
            };
            Some(now == *found)
        };
        let same = tokio::time::timeout(PROBE_TIMEOUT, same)
            .await
            .ok()
            .flatten()
            .unwrap_or(false);
        if !same {
            self.helpers.forget(&link.host);
        }
        same
    }

    /// Opens the journal stream of the host over `link` from the stored
    /// position: the verified helper's `journal` on one exec channel, with its
    /// stdin left open. One stream per host.
    async fn open_journal(
        &self,
        link: AgentLink,
        from: Option<Position>,
    ) -> Result<Box<dyn JournalStream>, EventSourceError> {
        let found = self.verified_helper(&link).await.ok_or_else(|| {
            EventSourceError::Refused(
                "no verified guard helper on this host: it is not installed, or its version or protocol is not this app's"
                    .into(),
            )
        })?;
        if !self.still_the_same(&link, &found).await {
            return Err(EventSourceError::Refused(
                "the guard helper on this host changed since it was verified".into(),
            ));
        }
        let slot = StreamSlot::take(&self.helpers.streams, &link.host)?;
        let mut words = vec![found.path, "journal".to_owned()];
        if let Some(position) = from {
            words.extend([
                "--generation".to_owned(),
                position.generation.to_string(),
                "--offset".to_owned(),
                position.offset.to_string(),
            ]);
        }
        let command = super::remote_command(&ExecRequest::new(words))
            .map_err(|error| EventSourceError::Failed(exec_text(&error)))?;
        let stream =
            tokio::time::timeout(PROBE_TIMEOUT, link.connection.open_stdout_control(&command))
                .await
                .map_err(|_| {
                    EventSourceError::Failed("the journal stream did not open in time".into())
                })?
                .map_err(|error| EventSourceError::Failed(error.to_string()))?;
        let signed = link.sign_in.clone();
        Ok(Box::new(SshJournal {
            stream,
            revoked: Box::pin(link.revoked()),
            signed: Box::pin(async move {
                match signed {
                    Some(key) => key.sign_in_changed().await,
                    None => std::future::pending().await,
                }
            }),
            _slot: slot,
        }))
    }
}

/// The helper's absolute path under `home`, or `None` when it is not plain: a
/// home with a space or a quote could not be run without quoting, and one with
/// an `=` would be read by `env` as an assignment (see [`is_plain_path`]).
fn helper_path(home: &str) -> Option<String> {
    let path = format!(
        "{}/{HELPER_FOLDER}/{HELPER_VERSION}/{HELPER_FILE}",
        home.trim_end_matches('/')
    );
    is_plain_path(&path).then_some(path)
}

fn exec_text(error: &ExecError) -> String {
    match error {
        ExecError::Unreachable(_) => "the host could not be reached".to_owned(),
        ExecError::TimedOut => "the host did not answer in time".to_owned(),
        _ => "the command could not be started on the host".to_owned(),
    }
}

/// The right to read one host's journal, held while its stream is open.
struct StreamSlot {
    open: Arc<Mutex<HashSet<HostId>>>,
    host: HostId,
}

impl StreamSlot {
    fn take(open: &Arc<Mutex<HashSet<HostId>>>, host: &HostId) -> Result<Self, EventSourceError> {
        if open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(host.clone())
        {
            Ok(Self {
                open: Arc::clone(open),
                host: host.clone(),
            })
        } else {
            Err(EventSourceError::Busy)
        }
    }
}

impl Drop for StreamSlot {
    fn drop(&mut self) {
        self.open
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.host);
    }
}

/// The journal's bytes as the helper prints them. Dropping it asks the channel
/// to end, which closes the helper's stdin and stops it.
struct SshJournal {
    stream: TerminalStream,
    revoked: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
    signed: std::pin::Pin<Box<dyn Future<Output = ()> + Send>>,
    _slot: StreamSlot,
}

impl JournalStream for SshJournal {
    fn next(&mut self) -> BoxFuture<'_, Result<Option<Vec<u8>>, EventSourceError>> {
        Box::pin(async move {
            loop {
                tokio::select! {
                    biased;
                    () = &mut self.revoked => {
                        return Err(EventSourceError::Failed(
                            "the host was disabled or changed".into(),
                        ));
                    }
                    () = &mut self.signed => {
                        return Err(EventSourceError::Failed(
                            "the sign-in of the host changed".into(),
                        ));
                    }
                    event = self.stream.events.recv() => match event {
                        Some(TerminalEvent::Output(bytes)) if !bytes.is_empty() => {
                            return Ok(Some(bytes));
                        }
                        Some(TerminalEvent::Output(_)) => {}
                        // The link dropped, or the helper ended cleanly: the
                        // stream is over, and a reader opens another from its
                        // position.
                        Some(
                            TerminalEvent::Lost
                            | TerminalEvent::Closed
                            | TerminalEvent::Exited { code: Some(0) },
                        )
                        | None => return Ok(None),
                        Some(TerminalEvent::Exited { code }) => {
                            return Err(EventSourceError::Failed(format!(
                                "the guard helper's journal ended with status {}",
                                code.map_or_else(|| "unknown".to_owned(), |c| c.to_string())
                            )));
                        }
                    },
                }
            }
        })
    }
}

impl Drop for SshJournal {
    fn drop(&mut self) {
        self.stream.terminator.terminate();
    }
}

impl HelperLocator for SshHosts {
    fn path<'a>(&'a self, host: &'a HostRef) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let link = self.agent_link(host).await.ok()?;
            self.verified_helper(&link).await.map(|found| found.path)
        })
    }
}

impl AgentEventSource for SshHosts {
    fn open<'a>(
        &'a self,
        host: &'a HostRef,
        from: Option<Position>,
    ) -> BoxFuture<'a, Result<Box<dyn JournalStream>, EventSourceError>> {
        Box::pin(async move {
            let link = self
                .agent_link(host)
                .await
                .map_err(|_| EventSourceError::NotConnected)?;
            self.open_journal(link, from).await
        })
    }
}

#[cfg(test)]
mod tests;

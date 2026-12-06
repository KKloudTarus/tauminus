// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Attach a Herdr session, and Start core (ADR 0044, "Start safety").
//!
//! Herdr's commands start a stopped core on Unix, and no `hc` option
//! prevents it, so both run only from a person's click. An attach reports
//! the step that failed and never a success it did not see:
//!
//! 1. Rescan: `server status` and `ls` in one call. The key is judged against
//!    that answer: the core id, the address, `state: live` and `created_ms`.
//! 2. `hc attach tN` in a PTY. An address that no longer exists makes the
//!    client exit with an error: what it said is the cause.
//! 3. `server status` on a second channel. A core id that differs says the
//!    core was reset; an uptime shorter than the time since the Rescan
//!    answered says a core started after it. Either closes the PTY.
//!
//! Until step 3 is settled, and a short time after, the PTY's output is held
//! and nothing reaches the view. A client that ends in that time is step 2's
//! failure. The attach shares the open-key table of tmux sessions: one
//! client holds a key at a time, whatever its runtime.

use std::time::Duration;

use tauminus_domain::RuntimeKind;
use tokio::time::Instant;

use super::attach::{AttachRequest, Attached, AttachedHow, Slot};
use super::*;
use crate::host_access::{HerdrAction, HerdrReply, HerdrRescan, HerdrStatus, herdr_attach_command};
use crate::ports::SshConnection;

/// Why a Herdr session on the host is not the one the key names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HerdrChange {
    /// Another core answers: its id changed, so its state was wiped.
    Reset,
    /// The core has no terminal at this address.
    Gone,
    /// The terminal is there, and its program finished.
    Finished,
    /// Another terminal now has this address: its creation time differs.
    WitnessChanged,
}

#[derive(Debug, Error)]
pub enum HerdrError {
    #[error(transparent)]
    Connect(#[from] ConnectError),
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error("this session is not on this host")]
    WrongHost,
    #[error("this session is already open")]
    AlreadyOpen,
    #[error("Herdr is not installed on this host, or not on the login shell's PATH")]
    NotInstalled,
    #[error(
        "Herdr core {0} needs an update: Tauminus supports Herdr core protocol generation 1, version 0.1.22 or later"
    )]
    NeedsUpdate(String),
    /// The check could not run or its answer cannot be trusted.
    #[error("{0}")]
    CheckFailed(String),
    /// The Herdr command ran and failed: what it said.
    #[error("Herdr said: {0}")]
    Refused(String),
    #[error("the Herdr session on the host is not the one this tab holds")]
    Changed(HerdrChange),
    /// Step 2 or 3 of an attach failed. Nothing is attached.
    #[error("Attach failed at step {step}: {cause}")]
    AttachFailed { step: u8, cause: String },
    /// Step 3 found a core that started after the Rescan. Nothing is attached.
    #[error(
        "The Herdr core on this host restarted while attaching. Nothing is attached. The attach itself may have started it."
    )]
    Restarted,
    /// Step 3 found another core id. Nothing is attached.
    #[error("The Herdr core on this host was reset while attaching. Nothing is attached.")]
    Reset,
}

/// How long after step 3 the output is still held: a client that failed to
/// attach ends by then. A client that attached keeps running and draws.
const SETTLE: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_millis(500)
};

/// Most bytes held before the attach is settled: a full screen is far below.
const MAX_HELD: usize = 4 * 1024 * 1024;

impl TmuxSessions {
    /// Attaches the Herdr terminal `request.key` names, after a Rescan the
    /// person asked for confirmed its core, its address and its creation
    /// time (`request.witness`, in milliseconds). Never starts a terminal.
    /// The Herdr command may start a stopped core, and the error then says so.
    ///
    /// # Errors
    /// [`HerdrError::Changed`] when the key no longer holds,
    /// [`HerdrError::AttachFailed`], [`HerdrError::Restarted`] and
    /// [`HerdrError::Reset`] for steps 2 and 3, and the check's own errors.
    pub async fn attach_herdr(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        request: AttachRequest,
        prompter: Arc<dyn Prompter>,
        sink: impl OutputSink,
        access: &SshHosts,
    ) -> Result<Attached, HerdrError> {
        if request.key.host != HostRef::Saved(login.host.clone()) {
            return Err(HerdrError::WrongHost);
        }
        if request.key.instance.kind() != RuntimeKind::Herdr {
            return Err(HerdrError::CheckFailed(
                "The session identity is not a Herdr one.".into(),
            ));
        }
        let Some(witness) = request.witness else {
            return Err(HerdrError::CheckFailed(
                "This session has no creation time to check before it attaches.".into(),
            ));
        };
        let claim = self.claim(&request.key).map_err(|error| match error {
            TmuxError::AlreadyOpen => HerdrError::AlreadyOpen,
            other => HerdrError::CheckFailed(other.to_string()),
        })?;
        let revoked = dial.revoked();
        let connection = dial
            .connect(login, prompter, Arc::clone(&login.credentials), false)
            .await?;
        let attach = self.attach_herdr_on(&connection, login, request, witness, sink, access);
        tokio::select! {
            biased;
            () = revoked => Err(ConnectError::HostDisabled.into()),
            () = login.sign_in_changed() => Err(ConnectError::LoginChanged.into()),
            result = attach => {
                let attached = result?;
                if let AttachedHow::Pty(session) = &attached.how {
                    claim.finish(Slot::Pty(*session));
                }
                Ok(attached)
            }
        }
    }

    /// Runs `hc server start` on the host. A core that runs already stays as
    /// it is and answers the same.
    ///
    /// # Errors
    /// [`HerdrError::NotInstalled`], [`HerdrError::NeedsUpdate`],
    /// [`HerdrError::Refused`] and [`HerdrError::CheckFailed`].
    pub async fn start_herdr(
        &self,
        dial: DialPermit<'_>,
        login: &Login,
        prompter: Arc<dyn Prompter>,
        access: &SshHosts,
    ) -> Result<(), HerdrError> {
        let revoked = dial.revoked();
        let connection = dial
            .connect(login, prompter, Arc::clone(&login.credentials), false)
            .await?;
        let start = access.run_herdr(&login.host, &connection, HerdrAction::Start);
        tokio::select! {
            biased;
            () = revoked => Err(ConnectError::HostDisabled.into()),
            () = login.sign_in_changed() => Err(ConnectError::LoginChanged.into()),
            result = start => result.map(|_| ()),
        }
    }

    async fn attach_herdr_on(
        &self,
        connection: &Arc<dyn SshConnection>,
        login: &Login,
        request: AttachRequest,
        witness: u64,
        sink: impl OutputSink,
        access: &SshHosts,
    ) -> Result<Attached, HerdrError> {
        // Step 1.
        let HerdrReply::Rescan(rescan) = access
            .run_herdr(&login.host, connection, HerdrAction::Rescan)
            .await?
        else {
            return Err(HerdrError::CheckFailed(
                "The reply of the Herdr command could not be read.".into(),
            ));
        };
        let answered = Instant::now();
        judge_herdr(&request.key, witness, &rescan)?;
        // Step 2.
        let command = herdr_attach_command(&request.key.runtime_id)?;
        let slot = self.sessions.reserve()?;
        let mut options = login.target.session.clone();
        options.command = Some(command);
        let stream = tokio::time::timeout(ANSWER, connection.open_shell(request.size, &options))
            .await
            .map_err(|_| step2("The host did not answer."))?
            .map_err(|error| step2(&error.to_string()))?;
        // Step 3, on a second channel, while the client's output is held.
        let check = async {
            let asked = Instant::now();
            let reply = access
                .run_herdr(&login.host, connection, HerdrAction::Status)
                .await;
            (asked, reply)
        };
        let stream = confirm_herdr(stream, check, answered, &rescan.status).await?;
        let session = self.sessions.attach(
            slot,
            stream,
            sink,
            SessionMeta {
                kind: SessionKind::Ssh,
                host: Some(login.saved()),
                transfers: false,
            },
        );
        Ok(Attached {
            key: request.key,
            witness,
            how: AttachedHow::Pty(session),
        })
    }
}

/// Judges `key` against what a Rescan read. O(terminals).
///
/// # Errors
/// [`HerdrError::Changed`] for each way the key does not hold, and
/// [`HerdrError::CheckFailed`] when the terminal has no creation time to
/// compare.
pub(crate) fn judge_herdr(
    key: &SessionKey,
    witness: u64,
    rescan: &HerdrRescan,
) -> Result<(), HerdrError> {
    if rescan.status.instance != key.instance {
        return Err(HerdrError::Changed(HerdrChange::Reset));
    }
    let terminal = rescan
        .terminals
        .iter()
        .find(|t| t.id == key.runtime_id)
        .ok_or(HerdrError::Changed(HerdrChange::Gone))?;
    match terminal.created_ms {
        None => Err(HerdrError::CheckFailed(
            "The Herdr core did not say when this terminal was created.".into(),
        )),
        Some(created) if created != witness => {
            Err(HerdrError::Changed(HerdrChange::WitnessChanged))
        }
        Some(_) if !terminal.live => Err(HerdrError::Changed(HerdrChange::Finished)),
        Some(_) => Ok(()),
    }
}

fn step2(cause: &str) -> HerdrError {
    HerdrError::AttachFailed {
        step: 2,
        cause: cause.to_owned(),
    }
}

/// Holds the client's output until step 3 says the core is the one the
/// Rescan read, and [`SETTLE`] after. Confirmed, what was held and what
/// follows go on in order; failed, the PTY closes and nothing is shown.
///
/// # Errors
/// Step 2 for a client that ended, with the first line it wrote; step 3 for a
/// check that failed, [`HerdrError::Reset`] and [`HerdrError::Restarted`].
pub(super) async fn confirm_herdr(
    stream: TerminalStream,
    check: impl Future<Output = (Instant, Result<HerdrReply, HerdrError>)>,
    answered: Instant,
    rescanned: &HerdrStatus,
) -> Result<TerminalStream, HerdrError> {
    let TerminalStream {
        input,
        mut events,
        terminator,
    } = stream;
    let mut guard = attach::Unconfirmed(Some(terminator));
    let mut held: Vec<u8> = Vec::new();
    let mut settle: Option<Instant> = None;
    let mut check = std::pin::pin!(check);
    let mut checked = false;
    loop {
        tokio::select! {
            (asked, reply) = &mut check, if !checked => {
                checked = true;
                let status = match reply {
                    Ok(HerdrReply::Status(status)) => status,
                    Ok(HerdrReply::Rescan(_)) => {
                        return Err(HerdrError::AttachFailed {
                            step: 3,
                            cause: "The reply of the Herdr command could not be read.".into(),
                        });
                    }
                    Err(error) => {
                        return Err(HerdrError::AttachFailed { step: 3, cause: error.to_string() });
                    }
                };
                if status.instance != rescanned.instance {
                    return Err(HerdrError::Reset);
                }
                // The core answered the Rescan before `answered` and this
                // check after `asked`: a core that ran all along has been up
                // at least that long.
                let between = asked.saturating_duration_since(answered).as_millis();
                if u128::from(status.uptime_ms) < between {
                    return Err(HerdrError::Restarted);
                }
                settle = Some(Instant::now() + SETTLE);
            }
            () = tokio::time::sleep_until(settle.unwrap_or_else(Instant::now)), if settle.is_some() => {
                break;
            }
            event = events.recv() => match event {
                Some(TerminalEvent::Output(bytes)) => {
                    held.extend_from_slice(&bytes);
                    if held.len() > MAX_HELD {
                        return Err(step2("Herdr sent too much before it attached."));
                    }
                }
                Some(TerminalEvent::Lost) => {
                    return Err(HerdrError::CheckFailed(
                        "The connection to the host was lost before Herdr attached.".into(),
                    ));
                }
                Some(TerminalEvent::Exited { .. } | TerminalEvent::Closed) | None => {
                    return Err(step2(&crate::host_access::herdr_message(&strip_escapes(&held))));
                }
            },
        }
    }
    let terminator = guard.0.take();
    let (forward, relayed) = mpsc::channel(64);
    tokio::spawn(async move {
        if !held.is_empty() && forward.send(TerminalEvent::Output(held)).await.is_err() {
            return;
        }
        while let Some(event) = events.recv().await {
            if forward.send(event).await.is_err() {
                return;
            }
        }
    });
    Ok(TerminalStream {
        input,
        events: relayed,
        terminator: terminator.unwrap_or_else(|| Box::new(attach::NoTerminator)),
    })
}

/// `bytes` without CSI and OSC escape sequences, so the message a client
/// wrote reads as text. O(n).
fn strip_escapes(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != 0x1b {
            out.push(bytes[i]);
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'[') => {
                i += 2;
                while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
                i += 1;
            }
            Some(b']') => {
                i += 2;
                while i < bytes.len() && bytes[i] != 0x07 && bytes[i] != 0x1b {
                    i += 1;
                }
                i += if bytes.get(i) == Some(&0x1b) { 2 } else { 1 };
            }
            _ => i += 2,
        }
    }
    out
}

#[cfg(test)]
mod tests;

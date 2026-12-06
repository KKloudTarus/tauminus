// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The guard broker and the helper install over IPC (ADR 0045, ADR 0043,
//! ADR 0038): what a guarded host has of the helper, the install the user asks
//! for, the stream of calls that wait for the user, and the reply to one.
//!
//! The commands are `guard_helper_status`, `guard_helper_install` and
//! `guard_reply`. The stream of approvals is `guard_approvals`: a Tauri channel
//! is opened by a command, so the stream has one of its own beside the three the
//! issue names. Nothing here starts a broker: `M6-06` does that when it wires
//! the guard into the launch plan, and until then agents stay refused on a
//! guarded host (`GuardedHostGate`).

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_app::HostBook;
use tauminus_app::guard_broker::ApprovalId;
use tauminus_app::guard_broker::wire::Choice;
use tauminus_app::guard_broker::{
    Action, Approval, ApprovalEvent, BrokerState, Bundled, GuardBroker, HelperInstaller,
    HelperSource, HelperStatus, InstallOffer, InstallOutcome, InstallRequest, MAX_HELPER_BYTES,
    Origin, PolicyError, PolicySource, ReplyError, Snapshot, Target, Why,
};
use tauminus_app::ports::BoxFuture;
use tauminus_app::state::StateStore;
use tauminus_domain::agent_journal::HELPER_VERSION;
use tauminus_domain::{HostId, HostsError};
use tauri::State;
use tauri::ipc::Channel;

use crate::ipc::{CommandError, ErrorCode};

/// The guard broker and the helper install, once the saved hosts and the state
/// database are there.
pub(crate) struct GuardState(pub(crate) Option<Arc<Guard>>);

pub(crate) struct Guard {
    pub(crate) broker: Arc<GuardBroker>,
    pub(crate) installer: Arc<HelperInstaller>,
    streams: Mutex<Vec<tauri::async_runtime::JoinHandle<()>>>,
}

impl Guard {
    pub(crate) fn new(broker: Arc<GuardBroker>, installer: Arc<HelperInstaller>) -> Self {
        Self {
            broker,
            installer,
            streams: Mutex::default(),
        }
    }
}

impl GuardState {
    fn ready(&self) -> Result<&Arc<Guard>, CommandError> {
        self.0
            .as_ref()
            .ok_or_else(|| CommandError::new(ErrorCode::StoreFailed, "the guard is unavailable"))
    }
}

/// Subscriptions to the approval stream at once: one per window is the norm.
const MAX_STREAMS: usize = 8;

// -- ports of the desktop --

/// The guard policy of the saved hosts, as the host book has it now.
pub(crate) struct BookPolicy(pub(crate) Arc<HostBook>);

impl PolicySource for BookPolicy {
    fn snapshot<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<Snapshot, PolicyError>> {
        Box::pin(async move {
            match self.0.guard_policy(host).await {
                Ok(policy) => Ok(Snapshot::from_policy(&policy)),
                Err(HostsError::NoSuchHost(_)) => Err(PolicyError::NoSuchHost),
                Err(_) => Err(PolicyError::Unavailable),
            }
        })
    }
}

/// The helper binaries of the app bundle: one file per target in `dir`, named
/// `tauminus-guard-<target triple>`, as `cargo xtask guard-helper` writes them.
/// A build that bundled none has none, and the guard says so: agents stay
/// unavailable on its guarded hosts.
pub(crate) struct BundledHelpers {
    dir: Option<PathBuf>,
    read: Mutex<HashMap<&'static str, Option<Bundled>>>,
}

impl BundledHelpers {
    pub(crate) fn new(dir: Option<PathBuf>) -> Self {
        Self {
            dir,
            read: Mutex::default(),
        }
    }

    fn load(&self, target: Target) -> Option<Bundled> {
        use std::io::Read as _;
        let path = self
            .dir
            .as_ref()?
            .join(format!("tauminus-guard-{}", target.triple()));
        let file = std::fs::File::open(path).ok()?;
        // One byte past the cap tells a file that is too large.
        let mut bytes = Vec::new();
        file.take(MAX_HELPER_BYTES as u64 + 1)
            .read_to_end(&mut bytes)
            .ok()?;
        Bundled::new(HELPER_VERSION, bytes).ok()
    }
}

impl HelperSource for BundledHelpers {
    fn helper(&self, target: Target) -> Option<Bundled> {
        self.read
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(target.triple())
            .or_insert_with(|| self.load(target))
            .clone()
    }
}

/// The id of this desktop for the guard: 16 random bytes in hex, made on first
/// use and kept in `state.db`. Only its digest reaches a host, in the name of
/// the broker's socket. The sync device id has no accessor, so the guard keeps
/// its own: all the ADR needs is an id that is stable here and differs between
/// devices.
pub(crate) async fn device_id(state: &Arc<dyn StateStore>) -> Option<String> {
    const KEY: &str = "guard.device";
    if let Ok(Some(id)) = state.setting(KEY.to_owned()).await {
        return Some(id);
    }
    let fresh = random_hex();
    match state
        .swap_setting(KEY.to_owned(), None, fresh.clone())
        .await
    {
        Ok(true) => Some(fresh),
        // Another writer made one first.
        Ok(false) => state.setting(KEY.to_owned()).await.ok().flatten(),
        Err(_) => None,
    }
}

/// 32 hex digits from the OS clock and the process: unique per call, which is all a
/// device id and a run seed need. Not a secret.
fn random_hex() -> String {
    use std::hash::{BuildHasher as _, Hasher as _};
    let state = std::collections::hash_map::RandomState::new();
    let mut parts = [0_u64; 2];
    for (n, part) in parts.iter_mut().enumerate() {
        let mut hasher = state.build_hasher();
        hasher.write_u64(n as u64);
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos()),
        );
        *part = hasher.finish();
    }
    format!("{:016x}{:016x}", parts[0], parts[1])
}

/// A number in `[0, 1)` for the retry jitter.
pub(crate) fn jitter() -> f64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos());
    f64::from(nanos % 1_000_000) / 1_000_000.0
}

/// Where run numbers start: so a view that outlives a restart cannot name a run
/// of the new process. Below 2^51, so every id stays an exact JSON number.
pub(crate) fn run_seed() -> u64 {
    let micros = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_micros()).unwrap_or(0));
    (micros & 0x7fff_ffff) << 20
}

// -- views --

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum GuardActionView {
    Install,
    Update,
    Retry,
}

impl From<Action> for GuardActionView {
    fn from(action: Action) -> Self {
        match action {
            Action::Install => Self::Install,
            Action::Update => Self::Update,
            Action::Retry => Self::Retry,
        }
    }
}

/// What the dialog of **Install helper** shows and confirms.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallOfferView {
    version: String,
    sha256: String,
    size: u32,
    account: String,
    path: String,
    steps: Vec<String>,
    /// The host name to type, when the guard is on for the host.
    confirm_name: Option<String>,
    /// Decimal digits: a revision may pass what a JSON number holds exactly in
    /// every reader, and a view never does arithmetic on it.
    policy_revision: String,
    update: bool,
}

/// A run, a request id or a revision as the view holds it: decimal digits.
fn digits(value: u64) -> String {
    value.to_string()
}

impl From<InstallOffer> for InstallOfferView {
    fn from(offer: InstallOffer) -> Self {
        Self {
            version: offer.version,
            sha256: offer.sha256,
            size: u32::try_from(offer.size).unwrap_or(u32::MAX),
            account: offer.account,
            path: offer.path,
            steps: offer.steps,
            confirm_name: offer.confirm_name,
            policy_revision: digits(offer.policy_revision),
            update: offer.update,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum HelperStateView {
    Installed {
        path: String,
        version: String,
    },
    /// Agents are unavailable on the host: `reason` says why in words and `code`
    /// is a fixed id. `action` is what the user can do, and `offer` is the
    /// install that action confirms.
    Unavailable {
        code: String,
        reason: String,
        action: Option<GuardActionView>,
        offer: Option<InstallOfferView>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum BrokerStateView {
    /// No broker runs for the host.
    None,
    Starting,
    Live,
    /// The channel ended; the next try is after a wait.
    Waiting {
        reason: String,
    },
    /// A retry cannot cure it.
    NeedsAttention {
        reason: String,
    },
    /// The host cannot run a broker until the user acts.
    Blocked {
        reason: String,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuardHelperStatusView {
    host_id: String,
    helper: HelperStateView,
    broker: BrokerStateView,
}

fn broker_view(state: Option<BrokerState>) -> BrokerStateView {
    match state {
        None => BrokerStateView::None,
        Some(BrokerState::Starting) => BrokerStateView::Starting,
        Some(BrokerState::Live(_)) => BrokerStateView::Live,
        Some(BrokerState::Waiting(why)) => BrokerStateView::Waiting {
            reason: why.to_owned(),
        },
        Some(BrokerState::NeedsAttention(why)) => BrokerStateView::NeedsAttention {
            reason: why.to_owned(),
        },
        Some(BrokerState::Blocked(why)) => BrokerStateView::Blocked {
            reason: why.message(),
        },
    }
}

fn helper_view(status: HelperStatus) -> HelperStateView {
    match status {
        HelperStatus::Installed { path, version } => HelperStateView::Installed { path, version },
        HelperStatus::Unavailable { why, offer } => HelperStateView::Unavailable {
            code: why.code().to_owned(),
            reason: why.message(),
            action: why.action().map(Into::into),
            offer: offer.map(Into::into),
        },
    }
}

/// What the user confirmed in the dialog: the offer as it was shown.
#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InstallRequestView {
    host_id: String,
    version: String,
    sha256: String,
    account: String,
    path: String,
    policy_revision: String,
    confirm_name: Option<String>,
}

fn host_id(text: &str) -> Result<HostId, CommandError> {
    HostId::parse(text)
        .map_err(|error| CommandError::new(ErrorCode::InvalidArgument, error.to_string()))
}

/// An id or a revision the view sent: decimal digits only, at most 2^53 - 1.
fn whole(text: &str) -> Result<u64, CommandError> {
    const MAX: u64 = (1 << 53) - 1;
    text.bytes()
        .all(|b| b.is_ascii_digit())
        .then(|| text.parse::<u64>().ok())
        .flatten()
        .filter(|value| *value <= MAX)
        .ok_or_else(|| {
            CommandError::new(
                ErrorCode::InvalidArgument,
                "a number the guard does not read",
            )
        })
}

impl TryFrom<InstallRequestView> for InstallRequest {
    type Error = CommandError;

    fn try_from(view: InstallRequestView) -> Result<Self, CommandError> {
        Ok(Self {
            host: host_id(&view.host_id)?,
            version: view.version,
            sha256: view.sha256,
            account: view.account,
            path: view.path,
            policy_revision: whole(&view.policy_revision)?,
            confirm_name: view.confirm_name,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuardInstallResultView {
    installed: bool,
    /// A fixed id: `installed`, `rejected`, `corrupted`, `noExec`, `checkFailed`,
    /// `unsafe` or `failed`.
    kind: String,
    message: String,
}

fn install_view(outcome: &InstallOutcome) -> GuardInstallResultView {
    let kind = match outcome {
        InstallOutcome::Installed { .. } => "installed",
        InstallOutcome::Rejected(_) => "rejected",
        InstallOutcome::Corrupted => "corrupted",
        InstallOutcome::NoExec => "noExec",
        InstallOutcome::CheckFailed => "checkFailed",
        InstallOutcome::Unsafe => "unsafe",
        InstallOutcome::Failed(_) => "failed",
    };
    GuardInstallResultView {
        installed: outcome.installed(),
        kind: kind.to_owned(),
        message: outcome.message(),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum GuardDecisionView {
    Allow,
    Deny,
}

/// The reply of the user to one call that waits.
#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct GuardReplyView {
    host_id: String,
    /// The run and request id the approval named, as it gave them.
    run: String,
    id: String,
    /// The policy revision the approval named.
    revision: String,
    decision: GuardDecisionView,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FindingView {
    rule: String,
    command: String,
}

/// A call that waits for the user, once.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ApprovalView {
    host_id: String,
    /// The channel run and the broker's request id: a call is named by the two,
    /// and a run number is never used twice.
    run: String,
    id: String,
    /// The policy revision the call was held under.
    revision: String,
    agent: String,
    session: Option<String>,
    cwd: String,
    command: String,
    findings: Vec<FindingView>,
}

fn approval_view(host: &HostId, approval: Approval) -> ApprovalView {
    ApprovalView {
        host_id: host.as_str().to_owned(),
        run: digits(approval.id.run),
        id: digits(approval.id.id),
        revision: digits(approval.revision),
        agent: approval.agent.as_str().to_owned(),
        session: approval.session.map(|key| key.as_str().to_owned()),
        cwd: approval.cwd,
        command: approval.command,
        findings: approval
            .findings
            .into_iter()
            .map(|(rule, command)| FindingView { rule, command })
            .collect(),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(
    tag = "kind",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
pub(crate) enum GuardApprovalEventView {
    Request {
        approval: ApprovalView,
    },
    /// A call the view showed is over, with the sentence for the dialog.
    Withdrawn {
        host_id: String,
        run: String,
        id: String,
        reason: String,
    },
    /// The subscription ended: the backend dropped it because the view fell
    /// behind. Subscribing again gives the calls that wait, once more.
    Closed,
}

fn event_view(event: ApprovalEvent) -> GuardApprovalEventView {
    match event {
        ApprovalEvent::Request { host, approval } => GuardApprovalEventView::Request {
            approval: approval_view(&host, approval),
        },
        ApprovalEvent::Withdrawn { host, id, why } => GuardApprovalEventView::Withdrawn {
            host_id: host.as_str().to_owned(),
            run: digits(id.run),
            id: digits(id.id),
            reason: reason_text(&why).to_owned(),
        },
    }
}

fn reason_text(why: &Why) -> &'static str {
    why.text()
}

fn reply_error(error: ReplyError) -> CommandError {
    match error {
        ReplyError::Unknown => CommandError::new(
            ErrorCode::NotFound,
            "That call has ended. The agent has to ask again.",
        ),
        ReplyError::Revision => CommandError::new(
            ErrorCode::NotAllowed,
            "The policy changed. The agent has to ask again.",
        ),
        ReplyError::NotLive => CommandError::new(
            ErrorCode::Unavailable,
            "The guard on this host is not running.",
        ),
        ReplyError::Busy => CommandError::new(ErrorCode::Busy, "The guard did not answer in time."),
    }
}

// -- commands --

/// What the host has of the guard helper and of its broker. Reads the host and
/// changes nothing on it.
#[tauri::command]
#[specta::specta]
pub(crate) async fn guard_helper_status(
    state: State<'_, GuardState>,
    host_id: String,
) -> Result<GuardHelperStatusView, CommandError> {
    let guard = state.ready()?;
    let id = self::host_id(&host_id)?;
    let helper = guard.installer.status(&id).await;
    Ok(GuardHelperStatusView {
        host_id,
        helper: helper_view(helper),
        broker: broker_view(guard.broker.state(&id)),
    })
}

/// Installs the helper on the host, after the user's yes. The dialog's offer
/// comes back as the request: the host and the account are read again and the
/// install runs only if they are what the user saw.
#[tauri::command]
#[specta::specta]
pub(crate) async fn guard_helper_install(
    state: State<'_, GuardState>,
    request: InstallRequestView,
) -> Result<GuardInstallResultView, CommandError> {
    let guard = Arc::clone(state.ready()?);
    let request = InstallRequest::try_from(request)?;
    let host = request.host.clone();
    // As a start: it runs to its record even if this call is dropped, so a
    // closed window does not leave a partial file or an open record.
    let installer = Arc::clone(&guard.installer);
    let outcome =
        tauri::async_runtime::spawn(async move { installer.install(request, Origin::User).await })
            .await
            .map_err(|error| CommandError::new(ErrorCode::Internal, error.to_string()))?;
    if outcome.installed() {
        // A broker parked for want of a helper tries again now.
        guard.broker.retry(&host);
    }
    Ok(install_view(&outcome))
}

/// Answers a call that waits for the user. The reply is written only if the
/// request names a call of the live run under the revision it was held under.
#[tauri::command]
#[specta::specta]
pub(crate) async fn guard_reply(
    state: State<'_, GuardState>,
    reply: GuardReplyView,
) -> Result<(), CommandError> {
    let guard = state.ready()?;
    let host = host_id(&reply.host_id)?;
    let id = ApprovalId {
        run: whole(&reply.run)?,
        id: whole(&reply.id)?,
    };
    let choice = match reply.decision {
        GuardDecisionView::Allow => Choice::Allow,
        GuardDecisionView::Deny => Choice::Deny,
    };
    guard
        .broker
        .reply(&host, id, whole(&reply.revision)?, choice)
        .await
        .map_err(reply_error)
}

/// Streams the calls that wait for the user: those waiting now, then each new
/// one once, and the end of each. A window that falls behind is dropped and
/// subscribes again.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn guard_approvals(
    state: State<'_, GuardState>,
    on_event: Channel<GuardApprovalEventView>,
) -> Result<(), CommandError> {
    let guard = state.ready()?;
    let mut streams = guard.streams.lock().unwrap_or_else(PoisonError::into_inner);
    streams.retain(|task| !task.inner().is_finished());
    if streams.len() >= MAX_STREAMS {
        return Err(CommandError::new(
            ErrorCode::LimitReached,
            "Too many approval subscriptions",
        ));
    }
    let Some(mut stream) = guard.broker.subscribe() else {
        return Err(CommandError::new(
            ErrorCode::LimitReached,
            "Too many approval subscriptions",
        ));
    };
    streams.push(tauri::async_runtime::spawn(async move {
        while let Some(event) = stream.next().await {
            if on_event.send(event_view(event)).is_err() {
                return;
            }
        }
        // The hub dropped this subscriber: say so, so the view subscribes again.
        let _ = on_event.send(GuardApprovalEventView::Closed);
    }));
    Ok(())
}

#[cfg(test)]
mod tests;

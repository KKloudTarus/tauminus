// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The agent CLIs and their sessions over IPC: the capability matrix the
//! launcher and Settings show (spec 9.1-R5), and the Agents list of every
//! host with start, cancel, resume and seen (9.1, 9.2, ADR 0037, ADR 0038).

use std::sync::{Arc, Mutex, PoisonError};

use serde::{Deserialize, Serialize};
use specta::Type;
use tauminus_agents::journal::{JournalReader, ReadEnd, Watched, journal_channel};
use tauminus_agents::{Capabilities, Support, matrix};
use tauminus_app::HostBook;
use tauminus_app::agents::{
    AgentChange, AgentError, AgentRow, AgentSessions, AttachSlot, ListEvent, StartRequest,
};
use tauminus_app::ports::{
    AgentEventSource, AgentInventory, AgentRuntime, AgentRuntimeError, AgentStart, AgentStarted,
    BoxFuture, EventSourceError, FoundAgent, HelperLocator, InventoryError, ProcessCheck,
    Reconciled, ScreenModel,
};
use tauminus_app::preflight::Preflight;
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::agent_status::{Activity, HostTime, InputKind, Source, TurnResult};
use tauminus_domain::preflight::{CheckStatus, HostInventory};
use tauminus_domain::{
    HostId, HostRef, LaunchPane, OsFamily, ProjectId, RuntimeId, RuntimeInstance, SessionId,
    SessionKey, TerminalSize,
};
use tauri::State;
use tauri::ipc::Channel;

use crate::ipc::{CommandError, ErrorCode};

#[cfg(test)]
mod tests;

/// Whether a capability can be used, and why not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(tag = "state", rename_all = "camelCase")]
pub(crate) enum SupportView {
    Available,
    /// Available on some hosts only; the reason names which.
    Limited {
        reason: String,
    },
    /// Needs the user's yes first.
    NeedsConsent {
        reason: String,
    },
    Unavailable {
        reason: String,
    },
}

impl From<Support> for SupportView {
    fn from(support: Support) -> Self {
        match support {
            Support::Available => Self::Available,
            Support::Limited(reason) => Self::Limited {
                reason: reason.to_owned(),
            },
            Support::NeedsConsent(reason) => Self::NeedsConsent {
                reason: reason.to_owned(),
            },
            Support::Unavailable(reason) => Self::Unavailable {
                reason: reason.to_owned(),
            },
        }
    }
}

/// The strongest status source a launch has. With `process` alone the
/// status stays Unknown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum StatusSourceView {
    Hook,
    Osc7501,
    Screen,
    Process,
}

impl From<Source> for StatusSourceView {
    fn from(source: Source) -> Self {
        match source {
            Source::Hook => Self::Hook,
            Source::Osc7501 => Self::Osc7501,
            Source::Screen => Self::Screen,
            // Weak evidence never holds a status, so it is never a launch's
            // source; it says as little as the process.
            Source::Weak | Source::Process => Self::Process,
        }
    }
}

/// One agent CLI's row of the matrix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentCapabilitiesView {
    /// `claude-code`, `codex`, `opencode`, `gemini-cli` or `custom`.
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) launch: SupportView,
    pub(crate) status: StatusSourceView,
    /// What limits the status source.
    pub(crate) status_note: Option<String>,
    pub(crate) structured: SupportView,
    pub(crate) resume: SupportView,
    pub(crate) pre_tool_hook: SupportView,
}

impl From<Capabilities> for AgentCapabilitiesView {
    fn from(caps: Capabilities) -> Self {
        Self {
            id: caps.cli.id().to_owned(),
            name: caps.cli.name().to_owned(),
            launch: caps.launch.into(),
            status: caps.status.into(),
            status_note: caps.status_note.map(str::to_owned),
            structured: caps.structured.into(),
            resume: caps.resume.into(),
            pre_tool_hook: caps.pre_tool_hook.into(),
        }
    }
}

/// The OS of the host an agent would run on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum HostFamilyView {
    Posix,
    Windows,
}

impl From<HostFamilyView> for OsFamily {
    fn from(family: HostFamilyView) -> Self {
        match family {
            HostFamilyView::Posix => Self::Posix,
            HostFamilyView::Windows => Self::Windows,
        }
    }
}

/// Every agent CLI's capabilities on a host of `family`, in the order the
/// launcher lists them. Without a family (the host's OS is not known yet),
/// a capability that depends on it is `limited` with the condition.
#[tauri::command]
#[specta::specta]
pub(crate) fn agent_capabilities(family: Option<HostFamilyView>) -> Vec<AgentCapabilitiesView> {
    matrix(family.map(Into::into))
        .into_iter()
        .map(Into::into)
        .collect()
}

/// The agent sessions of every host, and the subscriptions to their list.
pub(crate) struct AgentsState {
    pub(crate) sessions: Arc<AgentSessions>,
    /// The screen model of agent panes: what a pane shows becomes status.
    screens: Arc<dyn ScreenModel>,
    streams: Mutex<Vec<tauri::async_runtime::JoinHandle<()>>>,
    /// The hosts whose link the records follow, one task each.
    watching: Mutex<std::collections::HashMap<HostId, tokio::task::JoinHandle<()>>>,
    /// The other two sources of status: what reads a host's panes, and what
    /// reads its hook journal.
    sources: Sources,
    /// Per host, the process check and the journal reader that run for it.
    feeds: Mutex<std::collections::HashMap<HostId, Feeds>>,
}

/// List subscriptions at once: one per window is the norm.
const MAX_LIST_STREAMS: usize = 16;

/// How long the process check of a host waits between two reads of its panes:
/// one exec call per host per interval, however many agents there are.
pub(crate) const PROCESS_EVERY: std::time::Duration = std::time::Duration::from_secs(5);

/// What a journal reader waits before it opens its stream again, and the longer
/// wait after the host refused it.
const JOURNAL_RETRY: std::time::Duration = std::time::Duration::from_secs(5);
const JOURNAL_REFUSED: std::time::Duration = std::time::Duration::from_secs(60);

/// What feeds the rows besides an attached pane's screen.
pub(crate) struct Sources {
    /// Reads the host's panes for the agents' processes. `None` where the saved
    /// hosts could not be read: the rows then say the process is not checked.
    pub(crate) process: Option<Arc<dyn ProcessCheck>>,
    pub(crate) process_every: std::time::Duration,
    /// Where the guard helper is on a host. A journal is read only where it is
    /// known.
    pub(crate) helper: Arc<dyn HelperLocator>,
    /// The journal stream of a host. `None` where nothing can open one.
    pub(crate) journal: Option<Arc<dyn AgentEventSource>>,
    /// The launch keys the journal readers read by.
    pub(crate) watched: Watched,
}

/// What this build knows of the guard helper on a host: nothing. No part of
/// the app installs it or records its path yet (the helper install is its own
/// work, ADR 0043 and 0045), so every host is one with no helper, and its rows
/// say so rather than "hook events are not read".
pub(crate) struct NoHelperKnown;

impl HelperLocator for NoHelperKnown {
    fn path<'a>(&'a self, _host: &'a HostRef) -> BoxFuture<'a, Option<String>> {
        Box::pin(async { None })
    }
}

/// The tasks one host has: its process check and its journal reader.
#[derive(Default)]
struct Feeds {
    process: Option<tokio::task::JoinHandle<()>>,
    journal: Option<tokio::task::JoinHandle<()>>,
}

impl AgentsState {
    pub(crate) fn new(
        sessions: Arc<AgentSessions>,
        screens: Arc<dyn ScreenModel>,
        sources: Sources,
    ) -> Self {
        Self {
            sessions,
            screens,
            streams: Mutex::default(),
            watching: Mutex::default(),
            sources,
            feeds: Mutex::default(),
        }
    }

    /// An attached stream of an agent session joins the record's lifecycle:
    /// the row shows it attached, the pane's screen reports its status, and
    /// when the stream ends the row stays, detached and stale. A session that
    /// is not an agent's is no business of the records. An agent session the
    /// app has no record of (found by its marker after a restart) gets one,
    /// with no agent known. `slot` is the stream reserved before it opened;
    /// the cap was enforced then.
    pub(crate) fn enroll_stream(
        &self,
        manager: &tauminus_app::SessionManager,
        key: &SessionKey,
        slot: Option<AttachSlot>,
        session: SessionId,
        stream: &tauminus_app::agents::StreamHandle,
        size: TerminalSize,
    ) -> Result<(), CommandError> {
        if !manager.meta(session).is_ok_and(|meta| meta.agent) {
            return Ok(());
        }
        let slot = if let Some(slot) = slot {
            slot
        } else {
            match self.sessions.discovered(key.clone(), None, None, None) {
                Ok(()) | Err(AgentError::Duplicate) => {}
                Err(error) => return Err(error.into()),
            }
            self.sessions.reserve(key)?
        };
        self.sessions
            .stream_started(slot, session, stream, &*self.screens, size)?;
        Ok(())
    }

    /// Makes the records of `host` follow its link. An agent starts over the
    /// shared connection of the host, so the host monitor is started for it
    /// (it does not prompt or reset a link in use), and a drop of that
    /// connection is then seen: the records stay and go stale (9.2-R13).
    pub(crate) async fn watch_host(
        &self,
        hosts: &crate::hosts::Hosts,
        links: &crate::host_links::SavedLinks,
        host: &HostRef,
    ) {
        let HostRef::Saved(id) = host else {
            return;
        };
        if let Some(monitor) = crate::host_links::start_after_open(hosts, links, id).await {
            tauri::async_runtime::spawn(monitor);
        }
        let Some(status) = links.status(id) else {
            return;
        };
        {
            let mut watching = self.watching.lock().unwrap_or_else(PoisonError::into_inner);
            watching.retain(|_, task| !task.is_finished());
            if !watching.contains_key(id) {
                watching.insert(id.clone(), self.sessions.watch_link(id.clone(), status));
            }
        }
        self.start_feeds(host).await;
    }

    /// Starts the process check of `host` and, where its helper is known, its
    /// journal reader, once each: a task that has ended is started again. A
    /// host with no helper known says so on its rows, and no hook is read.
    async fn start_feeds(&self, host: &HostRef) {
        let HostRef::Saved(id) = host else {
            return;
        };
        let helper = self.sources.helper.path(host).await;
        let reader = match (&helper, &self.sources.journal) {
            (Some(_), Some(source)) => Some(Arc::clone(source)),
            _ => None,
        };
        self.sessions.set_helper_known(host, reader.is_some());
        let mut feeds = self.feeds.lock().unwrap_or_else(PoisonError::into_inner);
        let feed = feeds.entry(id.clone()).or_default();
        if let Some(check) = &self.sources.process
            && feed
                .process
                .as_ref()
                .is_none_or(tokio::task::JoinHandle::is_finished)
        {
            feed.process = Some(self.sessions.follow_processes(
                host.clone(),
                Arc::clone(check),
                self.sources.process_every,
            ));
        }
        if let Some(source) = reader
            && feed
                .journal
                .as_ref()
                .is_none_or(tokio::task::JoinHandle::is_finished)
        {
            feed.journal = Some(tokio::spawn(read_journal(
                Arc::downgrade(&self.sessions),
                host.clone(),
                source,
                self.sources.watched.clone(),
            )));
        }
    }

    /// Ends every list subscription, as when the view reloads.
    pub(crate) fn clear_streams(&self) {
        for task in self
            .streams
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .drain(..)
        {
            task.abort();
        }
    }
}

/// Reads the journal of `host` for as long as the use case lives, one stream
/// after another. Each stream has its own channel, which the use case follows:
/// the rows say hooks are read while it is open, and are stale by a gap when it
/// ends. The reader keeps its position, so a stream continues after the last
/// line it read, and a host that refuses the stream is asked again after a
/// longer wait.
async fn read_journal(
    sessions: std::sync::Weak<AgentSessions>,
    host: HostRef,
    source: Arc<dyn AgentEventSource>,
    watched: Watched,
) {
    let mut reader = JournalReader::new(host.clone(), watched, None);
    loop {
        let Some(live) = sessions.upgrade() else {
            return;
        };
        let (to, items) = journal_channel();
        let follower = live.follow_journal(host.clone(), items);
        drop(live);
        let ended = reader.read(&*source, &to).await;
        drop(to);
        let _ = follower.await;
        let wait = match ended {
            ReadEnd::Closed => return,
            ReadEnd::Failed(EventSourceError::Refused(_)) => JOURNAL_REFUSED,
            ReadEnd::Ended | ReadEnd::Failed(_) => JOURNAL_RETRY,
        };
        tokio::time::sleep(wait).await;
    }
}

/// The host's own record of each agent CLI, from the host check, as the
/// launcher plans from it.
pub(crate) struct PreflightInventory(pub(crate) Arc<Preflight>);

impl AgentInventory for PreflightInventory {
    fn find<'a>(
        &'a self,
        host: &'a HostRef,
        cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        Box::pin(async move {
            let inventory = self
                .0
                .inventory_get(host)
                .await
                .map_err(|error| InventoryError(error.to_string()))?;
            found_agent(&inventory, cli)
        })
    }

    /// Checking one agent alone is not a check the host check offers: the
    /// whole host is checked from Host tools, and its result is read here.
    fn refresh<'a>(
        &'a self,
        _host: &'a HostRef,
        _cli: AgentCli,
    ) -> BoxFuture<'a, Result<Option<FoundAgent>, InventoryError>> {
        Box::pin(async {
            Err(InventoryError(
                "an agent is checked again with the host check, from Host tools".into(),
            ))
        })
    }
}

/// What the last host check says of `cli`: where it is, that it is not
/// there, or why that is not known. The facts of a check that failed stand
/// for what they are, the last known ones.
fn found_agent(
    inventory: &HostInventory,
    cli: AgentCli,
) -> Result<Option<FoundAgent>, InventoryError> {
    let group = cli
        .command()
        .ok_or_else(|| InventoryError("a custom command is not part of the host check".into()))?;
    let Some(probe) = inventory.probe(group) else {
        return Err(InventoryError(
            "this host has not been checked yet: run the host check first".into(),
        ));
    };
    let last_known = || {
        probe.data.first().map(|found| FoundAgent {
            executable: found.path.clone(),
            version: found.version.clone(),
        })
    };
    match probe.status {
        CheckStatus::Found => Ok(last_known()),
        CheckStatus::NotFound => Ok(None),
        CheckStatus::Failed => last_known().map(Some).ok_or_else(|| {
            InventoryError(
                probe
                    .reason
                    .clone()
                    .unwrap_or_else(|| "the last host check failed".into()),
            )
        }),
        CheckStatus::Unsupported => {
            Err(InventoryError(probe.reason.clone().unwrap_or_else(|| {
                "this host cannot be checked for agents".into()
            })))
        }
    }
}

/// Whether a saved host's prod guard is on.
pub(crate) trait HostGuards: Send + Sync + 'static {
    /// `Err` when the host cannot be looked up.
    fn guarded<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<bool, String>>;
}

impl HostGuards for HostBook {
    fn guarded<'a>(&'a self, host: &'a HostId) -> BoxFuture<'a, Result<bool, String>> {
        Box::pin(async move {
            self.reading()
                .await
                .guarded(host)
                .map_err(|error| error.to_string())
        })
    }
}

/// Starts nothing on a guarded host (ADR 0006, ADR 0038): an agent with no
/// pre-tool check does not run where the prod guard is on, and the guard
/// broker that would check its tool calls does not exist yet. A host whose
/// guard state cannot be read counts as guarded. Every start goes through
/// here, a resume included, since both are [`AgentRuntime::start`]; a cancel
/// stops a turn the user already runs and passes.
///
/// Remove this wrapper when the guard check is part of the launch plan
/// (M6-06 for Claude Code, M6-07 for Codex and the others): then the plan
/// decides per agent, and a custom command stays refused on a guarded host.
pub(crate) struct GuardedHostGate {
    inner: Arc<dyn AgentRuntime>,
    guards: Arc<dyn HostGuards>,
}

impl GuardedHostGate {
    pub(crate) fn new(inner: Arc<dyn AgentRuntime>, guards: Arc<dyn HostGuards>) -> Self {
        Self { inner, guards }
    }
}

impl AgentRuntime for GuardedHostGate {
    fn start<'a>(
        &'a self,
        start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
        Box::pin(async move {
            // This computer has no prod guard.
            if let HostRef::Saved(id) = &start.host
                && self.guards.guarded(id).await.unwrap_or(true)
            {
                return Err(AgentRuntimeError::Unavailable(
                    "agents wait for the guard on guarded hosts".into(),
                ));
            }
            self.inner.start(start).await
        })
    }

    fn cancel<'a>(
        &'a self,
        key: &'a SessionKey,
        cli: Option<AgentCli>,
        pane: Option<LaunchPane>,
        launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        self.inner.cancel(key, cli, pane, launch)
    }

    /// Finding the pane of an agent sends nothing, so the guard has nothing
    /// to decide: the wrapper forwards it, or a start with no recorded pane
    /// could never recover it through Cancel.
    fn locate_pane<'a>(
        &'a self,
        key: &'a SessionKey,
        launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        self.inner.locate_pane(key, launch)
    }

    /// Settling an earlier start sends nothing new to the host: it only looks
    /// for what an unconfirmed start made, so the guard has nothing to decide.
    fn reconcile_one<'a>(
        &'a self,
        host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>> {
        self.inner.reconcile_one(host)
    }

    /// What the runtime kept of the host's unconfirmed starts goes with the
    /// host: the wrapper hides the runtime from the link watcher, so it
    /// passes the removal on.
    fn host_removed(&self, host: &HostRef) {
        self.inner.host_removed(host);
    }
}

/// The runtime of a build where the saved hosts or the host checks could not
/// be read: it starts nothing and says why.
pub(crate) struct Offline(pub(crate) String);

impl AgentRuntime for Offline {
    fn start<'a>(
        &'a self,
        _start: &'a AgentStart,
    ) -> BoxFuture<'a, Result<AgentStarted, AgentRuntimeError>> {
        Box::pin(async { Err(AgentRuntimeError::Unavailable(self.0.clone())) })
    }

    fn cancel<'a>(
        &'a self,
        _key: &'a SessionKey,
        _cli: Option<AgentCli>,
        _pane: Option<LaunchPane>,
        _launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<(), AgentRuntimeError>> {
        Box::pin(async { Err(AgentRuntimeError::Unavailable(self.0.clone())) })
    }

    fn locate_pane<'a>(
        &'a self,
        _key: &'a SessionKey,
        _launch: Option<&'a LaunchToken>,
    ) -> BoxFuture<'a, Result<Option<LaunchPane>, AgentRuntimeError>> {
        Box::pin(async { Err(AgentRuntimeError::Unavailable(self.0.clone())) })
    }

    fn reconcile_one<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Option<Reconciled>, AgentRuntimeError>> {
        Box::pin(async { Ok(None) })
    }

    fn host_removed(&self, _host: &HostRef) {}
}

impl From<AgentError> for CommandError {
    fn from(error: AgentError) -> Self {
        let code = match &error {
            AgentError::Cap => ErrorCode::LimitReached,
            AgentError::NotFound | AgentError::Runtime(AgentRuntimeError::NotFound) => {
                ErrorCode::NotFound
            }
            AgentError::Duplicate => ErrorCode::Internal,
            AgentError::NoConversation => ErrorCode::NotAllowed,
            AgentError::Runtime(AgentRuntimeError::Unavailable(_)) => ErrorCode::Unsupported,
            AgentError::Runtime(AgentRuntimeError::Failed(_)) => ErrorCode::LaunchFailed,
            AgentError::Runtime(AgentRuntimeError::MayExist(_) | AgentRuntimeError::Full(_)) => {
                ErrorCode::Unconfirmed
            }
        };
        Self::new(code, error.to_string())
    }
}

/// A session key over IPC: the host, the runtime instance and the id the
/// runtime gave the session. Opaque to the view, which compares keys whole.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentKeyView {
    /// The saved host; `null` for this computer.
    pub(crate) host_id: Option<String>,
    pub(crate) instance: String,
    pub(crate) runtime_id: String,
}

impl From<&SessionKey> for AgentKeyView {
    fn from(key: &SessionKey) -> Self {
        Self {
            host_id: match &key.host {
                HostRef::Local => None,
                HostRef::Saved(id) => Some(id.as_str().to_owned()),
            },
            instance: key.instance.as_str().to_owned(),
            runtime_id: key.runtime_id.as_str().to_owned(),
        }
    }
}

impl TryFrom<AgentKeyView> for SessionKey {
    type Error = CommandError;

    fn try_from(view: AgentKeyView) -> Result<Self, CommandError> {
        let invalid = |what: &str| CommandError::new(ErrorCode::InvalidArgument, what.to_owned());
        Ok(Self::new(
            host_ref(view.host_id.as_deref())?,
            RuntimeInstance::parse(&view.instance).map_err(|e| invalid(&e.to_string()))?,
            RuntimeId::parse(&view.runtime_id).map_err(|e| invalid(&e.to_string()))?,
        ))
    }
}

fn host_ref(id: Option<&str>) -> Result<HostRef, CommandError> {
    id.map_or(Ok(HostRef::Local), |id| {
        HostId::parse(id)
            .map(HostRef::Saved)
            .map_err(|e| CommandError::new(ErrorCode::InvalidArgument, e.to_string()))
    })
}

/// What the agent does now (spec 2.1). The same words everywhere (2.3-R9).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum ActivityView {
    Starting,
    Working,
    NeedsInput,
    Idle,
    Unknown,
}

/// What Needs input waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum InputKindView {
    Permission,
    Question,
    SignIn,
}

/// How the last turn ended (spec 2.2); `null` is not known, never success.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum TurnResultView {
    Completed,
    Failed,
    Cancelled,
    Interrupted,
    Unconfirmed,
}

/// The source of the latest report that changed or confirmed the status.
/// `weak` means a bell or a notification only suggests the Needs input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) enum EvidenceSourceView {
    Hook,
    Osc7501,
    Screen,
    Weak,
    Process,
}

/// One agent session of the Agents list.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentRowView {
    pub(crate) key: AgentKeyView,
    /// The agent CLI's id; `null` for a session found without a launch.
    pub(crate) cli: Option<String>,
    pub(crate) project_id: Option<String>,
    pub(crate) activity: ActivityView,
    pub(crate) input_kind: Option<InputKindView>,
    pub(crate) result: Option<TurnResultView>,
    pub(crate) source: Option<EvidenceSourceView>,
    /// Evidence may have been missed: a lost link, a detach or a journal
    /// gap. The status may be cached.
    pub(crate) stale: bool,
    /// When the status last changed, on the host's clock.
    pub(crate) changed_ms: f64,
    pub(crate) attached: bool,
    /// A Completed or Failed result this device has not shown.
    pub(crate) unseen: bool,
    /// The agent CLI's conversation id, to resume it; never the identity.
    pub(crate) conversation: Option<String>,
    /// What reports status on the session's host.
    pub(crate) tracked: String,
}

impl From<&AgentRow> for AgentRowView {
    fn from(row: &AgentRow) -> Self {
        let state = row.state;
        #[expect(
            clippy::cast_precision_loss,
            reason = "Unix milliseconds fit JavaScript Date's numeric representation"
        )]
        let changed_ms = state.changed_at().0 as f64;
        Self {
            key: (&row.key).into(),
            cli: row.cli.map(|cli| cli.id().to_owned()),
            project_id: row.project.as_ref().map(|id| id.as_str().to_owned()),
            activity: match state.activity() {
                Activity::Starting => ActivityView::Starting,
                Activity::Working => ActivityView::Working,
                Activity::NeedsInput => ActivityView::NeedsInput,
                Activity::Idle => ActivityView::Idle,
                Activity::Unknown => ActivityView::Unknown,
            },
            input_kind: state.input_kind().map(|kind| match kind {
                InputKind::Permission => InputKindView::Permission,
                InputKind::Question => InputKindView::Question,
                InputKind::SignIn => InputKindView::SignIn,
            }),
            result: state.result().map(|result| match result {
                TurnResult::Completed => TurnResultView::Completed,
                TurnResult::Failed => TurnResultView::Failed,
                TurnResult::Cancelled => TurnResultView::Cancelled,
                TurnResult::Interrupted => TurnResultView::Interrupted,
                TurnResult::Unconfirmed => TurnResultView::Unconfirmed,
            }),
            source: state.source().map(|source| match source {
                Source::Hook => EvidenceSourceView::Hook,
                Source::Osc7501 => EvidenceSourceView::Osc7501,
                Source::Screen => EvidenceSourceView::Screen,
                Source::Weak => EvidenceSourceView::Weak,
                Source::Process => EvidenceSourceView::Process,
            }),
            stale: state.is_stale(),
            changed_ms,
            attached: row.attached.is_some(),
            unseen: row.unseen,
            conversation: row.conversation.as_ref().map(|c| c.as_str().to_owned()),
            tracked: row.tracking.describe(),
        }
    }
}

/// What the list stream sends: every row first, and again after the view
/// fell behind; then one change per update.
#[derive(Debug, Clone, PartialEq, Serialize, Type)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub(crate) enum AgentListEventView {
    Rows { rows: Vec<AgentRowView> },
    Row { row: AgentRowView },
    Removed { key: AgentKeyView },
}

impl From<ListEvent> for AgentListEventView {
    fn from(event: ListEvent) -> Self {
        match event {
            ListEvent::Rows(rows) => Self::Rows {
                rows: rows.iter().map(Into::into).collect(),
            },
            ListEvent::Change(AgentChange::Row(row)) => Self::Row {
                row: row.as_ref().into(),
            },
            ListEvent::Change(AgentChange::Removed(key)) => Self::Removed { key: (&key).into() },
        }
    }
}

/// What to start.
#[derive(Debug, Clone, Deserialize, Type)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentStartView {
    /// The saved host; `null` for this computer.
    pub(crate) host_id: Option<String>,
    /// `claude-code`, `codex`, `opencode`, `gemini-cli` or `custom`.
    pub(crate) cli: String,
    pub(crate) args: Vec<String>,
    pub(crate) project_id: Option<String>,
    pub(crate) folder: Option<String>,
    /// The executable of a custom command.
    pub(crate) executable: Option<String>,
}

impl TryFrom<AgentStartView> for StartRequest {
    type Error = CommandError;

    fn try_from(view: AgentStartView) -> Result<Self, CommandError> {
        let invalid = |what: String| CommandError::new(ErrorCode::InvalidArgument, what);
        Ok(Self {
            host: host_ref(view.host_id.as_deref())?,
            cli: AgentCli::from_id(&view.cli)
                .ok_or_else(|| invalid(format!("no agent CLI is called {:?}", view.cli)))?,
            args: view.args,
            project: view
                .project_id
                .map(|id| ProjectId::parse(&id).map_err(|e| invalid(e.to_string())))
                .transpose()?,
            folder: view.folder,
            executable: view.executable,
        })
    }
}

/// Starts an agent in a new runtime session and answers with its key. The
/// session opens without agent forwarding and gets no password fill or
/// vault secret (27-R8).
#[tauri::command]
#[specta::specta]
pub(crate) async fn agent_start(
    agents: State<'_, AgentsState>,
    hosts: State<'_, crate::hosts::Hosts>,
    links: State<'_, Arc<crate::host_links::SavedLinks>>,
    request: AgentStartView,
) -> Result<AgentKeyView, CommandError> {
    let request: StartRequest = request.try_into()?;
    let host = request.host.clone();
    let sessions = Arc::clone(&agents.sessions);
    // The start runs on its own task: a call that is dropped between the
    // host making the session and the record being made would otherwise
    // leave a session running that the list does not show.
    let started = tauri::async_runtime::spawn(async move { sessions.start(request).await })
        .await
        .map_err(|error| CommandError::new(ErrorCode::Internal, error.to_string()))?;
    followed(&agents, &hosts, &links, &host, &started).await;
    Ok((&started?).into())
}

/// A start that made a session, or may have, puts the host's records on its
/// link: a drop of the link is seen for them.
async fn followed(
    agents: &AgentsState,
    hosts: &crate::hosts::Hosts,
    links: &crate::host_links::SavedLinks,
    host: &HostRef,
    started: &Result<SessionKey, AgentError>,
) {
    // A full host may have had sessions of earlier starts listed as rows.
    let may_exist = matches!(
        started,
        Err(AgentError::Runtime(
            AgentRuntimeError::MayExist(_) | AgentRuntimeError::Full(_)
        ))
    );
    if started.is_ok() || may_exist {
        agents.watch_host(hosts, links, host).await;
    }
}

/// Streams the Agents list of every host: every row, then each change.
/// A lost link marks rows stale and never removes one.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn agent_list(
    agents: State<'_, AgentsState>,
    on_event: Channel<AgentListEventView>,
) -> Result<(), CommandError> {
    let mut streams = agents
        .streams
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    streams.retain(|task| !task.inner().is_finished());
    if streams.len() >= MAX_LIST_STREAMS {
        return Err(CommandError::new(
            ErrorCode::LimitReached,
            "Too many Agents list subscriptions",
        ));
    }
    let mut list = agents.sessions.subscribe();
    streams.push(tauri::async_runtime::spawn(async move {
        while let Some(event) = list.next().await {
            if on_event.send(event.into()).is_err() {
                break;
            }
        }
    }));
    Ok(())
}

/// Sends the agent CLI's cancel key to the session: the user asked to stop
/// the turn.
#[tauri::command]
#[specta::specta]
pub(crate) async fn agent_cancel(
    agents: State<'_, AgentsState>,
    key: AgentKeyView,
) -> Result<(), CommandError> {
    Ok(agents.sessions.cancel(&key.try_into()?).await?)
}

/// Starts the session's conversation again in a new session; the old row
/// stays.
#[tauri::command]
#[specta::specta]
pub(crate) async fn agent_resume(
    agents: State<'_, AgentsState>,
    hosts: State<'_, crate::hosts::Hosts>,
    links: State<'_, Arc<crate::host_links::SavedLinks>>,
    key: AgentKeyView,
) -> Result<AgentKeyView, CommandError> {
    let old: SessionKey = key.try_into()?;
    let host = old.host.clone();
    let sessions = Arc::clone(&agents.sessions);
    // As a start: it runs to its record even if this call is dropped.
    let started = tauri::async_runtime::spawn(async move { sessions.resume(&old).await })
        .await
        .map_err(|error| CommandError::new(ErrorCode::Internal, error.to_string()))?;
    followed(&agents, &hosts, &links, &host, &started).await;
    Ok((&started?).into())
}

/// This device showed the session's result to the user.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn agent_seen(
    agents: State<'_, AgentsState>,
    key: AgentKeyView,
) -> Result<(), CommandError> {
    Ok(agents.sessions.seen(&key.try_into()?)?)
}

/// This computer's time, for when a record starts. It never decides a
/// status. Evidence carries the host's own time, and a record's time never
/// goes back, so on a host whose clock is behind this one the row shows the
/// start time until the host's clock passes it.
pub(crate) fn now() -> HostTime {
    HostTime(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX)),
    )
}

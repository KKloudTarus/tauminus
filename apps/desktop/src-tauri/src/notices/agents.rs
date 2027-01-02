// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Agent notifications, derived exclusively from the backend's two live
//! lists: the agents started from the app, and the runs found in ordinary
//! terminals (ADR 0051). One gate serves both.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tauminus_app::SessionManager;
use tauminus_app::agents::{AgentChange, AgentRow, AgentSessions, ListEvent};
use tauminus_app::observer::{
    ChangeKind, Observation as ObservedRun, ObservationId, Observations, StreamItem,
};
use tauminus_domain::agent_launch::AgentCli;
use tauminus_domain::agent_status::Activity;
use tauminus_domain::notify_gate::{Notice, NoticeKey, NotifyGate, result_notice};
use tauminus_domain::settings::Value;
use tauminus_domain::{HostId, HostRef, ProjectId, SessionId, SessionKey};
use tauri::{AppHandle, Manager, Runtime, State};
use tokio::time::Instant;

use crate::agents::{AgentKeyView, AgentsState};
use crate::ipc::{CommandError, SessionHandle};
use crate::observed_agents::ObservedAgents;
use crate::projects::ProjectsState;
use crate::settings::Settings;

pub(crate) struct AgentNotices {
    launch: String,
    /// The runtime's clock, so a test can pause it.
    started: Instant,
    state: Arc<Mutex<Device>>,
}

#[derive(Default)]
struct Device {
    gate: NotifyGate,
    /// The session can already hold another run when a final Failed goes out.
    pending_runs: HashMap<SessionId, (ObservationId, Found)>,
    pane: Option<NoticeKey>,
    focused: bool,
}

impl Device {
    fn pending_for_another_run(&self, session: SessionId, id: ObservationId) -> bool {
        self.pending_runs
            .get(&session)
            .is_some_and(|(run, _)| *run != id)
    }
}

impl Default for AgentNotices {
    fn default() -> Self {
        Self {
            launch: format!("{:032x}", rand::random::<u128>()),
            started: Instant::now(),
            state: Arc::default(),
        }
    }
}

impl AgentNotices {
    fn lock(&self) -> std::sync::MutexGuard<'_, Device> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
    pub(crate) fn focus(&self, focused: bool) {
        let mut s = self.lock();
        s.focused = focused;
        let shown = s.pane.clone().filter(|_| focused);
        s.gate.shown(shown);
    }
    pub(crate) fn cancel(&self, key: &SessionKey) {
        self.lock().gate.cancel(&NoticeKey::Managed(key.clone()));
    }

    /// The hub accepted the mark before we took the notice lock. A new
    /// question can also arrive without changing the last result serial.
    pub(crate) fn observed_seen(
        &self,
        hub: &dyn Observations,
        session: SessionId,
        id: ObservationId,
        serial: u64,
    ) {
        self.seen_if(&NoticeKey::Observed(session), || {
            hub.snapshot().rows.iter().any(|row| {
                row.id == id
                    && row.session == session
                    && row.status.result_serial == serial
                    && !row.status.activity.needs_input()
            })
        });
    }

    /// As [`Self::observed_seen`], for an agent started from the app. A mark
    /// with no serial is for whatever result the row has.
    pub(crate) fn managed_seen(
        &self,
        sessions: &AgentSessions,
        key: &SessionKey,
        serial: Option<u64>,
    ) {
        self.seen_if(&NoticeKey::Managed(key.clone()), || {
            sessions.row(key).is_some_and(|row| {
                serial.is_none_or(|serial| row.state.result_serial() == serial)
                    && !row.state.activity().needs_input()
            })
        });
    }

    fn seen_if(&self, key: &NoticeKey, still_current: impl FnOnce() -> bool) {
        let mut device = self.lock();
        // A delayed acknowledgement cannot discard a newer pending notification.
        if still_current() {
            device.gate.seen(key);
        }
    }
}

/// What this device has selected: the pane's agent by its key, or else the
/// pane's session, where a run found in it would show.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn agent_notice_pane(
    notices: State<'_, AgentNotices>,
    key: Option<AgentKeyView>,
    session: Option<SessionHandle>,
) -> Result<(), CommandError> {
    let key = key
        .map(SessionKey::try_from)
        .transpose()?
        .map(NoticeKey::Managed)
        .or_else(|| session.map(|session| NoticeKey::Observed(session.into())));
    let mut s = notices.lock();
    s.pane.clone_from(&key);
    let focused = s.focused;
    s.gate.shown(key.filter(|_| focused));
    Ok(())
}

/// Read this session's mute state, optionally changing it on this device.
#[tauri::command]
#[specta::specta]
#[expect(clippy::needless_pass_by_value, reason = "Tauri injects command state")]
pub(crate) fn agent_notice_mute(
    notices: State<'_, AgentNotices>,
    agents: State<'_, AgentsState>,
    key: AgentKeyView,
    muted: Option<bool>,
) -> Result<bool, CommandError> {
    let key = SessionKey::try_from(key)?;
    if !agents.sessions.is_agent(&key) {
        return Ok(false);
    }
    let key = NoticeKey::Managed(key);
    let mut state = notices.lock();
    if let Some(muted) = muted {
        state.gate.mute(&key, muted);
    }
    Ok(state.gate.is_muted(&key))
}

/// A `clear` makes a finished turn Unknown, and an `idle` after it Idle, with
/// no new result: a pending notice takes the two as one.
const fn settled(activity: Activity) -> Activity {
    match activity {
        Activity::Unknown => Activity::Idle,
        other => other,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Observation {
    activity: Activity,
    serial: u64,
    request: u64,
    stale: bool,
}

impl Observation {
    fn deadline(
        self,
        last: Option<Self>,
        gate: &mut NotifyGate,
        now: Duration,
        key: &NoticeKey,
        kind: Option<Notice>,
        unseen: bool,
    ) -> Option<(Duration, Notice)> {
        if self.activity.is_working() && last.is_none_or(|old| !old.activity.is_working()) {
            gate.working(key);
        }
        if let Some(kind) = kind {
            return gate.report(now, key, kind).map(|due| (due, kind));
        }
        let finished = self.serial != last.map_or(0, |old| old.serial);
        let resolved = !self.activity.needs_input()
            && (!unseen || last.is_some_and(|old| old.activity.needs_input()));
        if finished || resolved {
            gate.seen(key);
            return None;
        }
        // Before the deadline the original timer still owns the delivery.
        let recovered = last
            == Some(Self {
                stale: true,
                ..self
            });
        gate.pending(key)
            .filter(|(due, _)| recovered && *due <= now)
    }
}

impl From<&AgentRow> for Observation {
    fn from(row: &AgentRow) -> Self {
        Self {
            activity: settled(row.state.activity()),
            serial: row.state.result_serial(),
            request: row.request,
            stale: row.state.is_stale(),
        }
    }
}

pub(crate) fn watch<R: Runtime>(app: AppHandle<R>) {
    let mut list = app.state::<AgentsState>().sessions.subscribe();
    let managed = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut watcher = Watcher::default();
        while let Some(event) = list.next().await {
            watcher.observe(&managed, event, show_native);
        }
    });
    let hub = app.state::<ObservedAgents>().observations();
    let mut stream = hub.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut watcher = ObservedWatcher::default();
        watcher.reload(&app, &hub);
        while let Some(item) = stream.next().await {
            watcher.observe(&app, &hub, item, show_native);
        }
    });
}

#[derive(Default)]
struct Watcher {
    known: HashMap<SessionKey, Observation>,
    /// Each pending notice, and whether it is a Failed, which outlives the
    /// row: an agent that died is removed right after its failure is told.
    timers: HashMap<SessionKey, (tokio::task::JoinHandle<()>, bool)>,
}

impl Watcher {
    /// Runs inside the runtime: a pending notice is a task on it.
    fn observe<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        event: ListEvent,
        show: impl FnOnce(&AppHandle<R>, &AgentNotification) + Send + 'static,
    ) {
        let notices = app.state::<AgentNotices>();
        match event {
            ListEvent::Rows(rows) => {
                for (_, (timer, _)) in self.timers.drain() {
                    timer.abort();
                }
                let snapshot: HashMap<_, _> = rows
                    .iter()
                    .map(|r| (r.key.clone(), Observation::from(r)))
                    .collect();
                let mut device = notices.lock();
                for key in self.known.keys() {
                    let notice = NoticeKey::Managed(key.clone());
                    if snapshot.contains_key(key) {
                        device.gate.seen(&notice);
                    } else {
                        device.gate.remove(&notice);
                    }
                }
                self.known = snapshot;
            }
            ListEvent::Change(AgentChange::Removed(key)) => {
                self.known.remove(&key);
                // The failure of the run that ended goes out still; its
                // delivery forgets the session.
                if let Some((timer, failed)) = self.timers.remove(&key) {
                    if failed && !timer.is_finished() {
                        return;
                    }
                    timer.abort();
                }
                notices.lock().gate.remove(&NoticeKey::Managed(key));
            }
            ListEvent::Change(AgentChange::Row(row, kind)) => {
                let kind = kind.filter(|notice| match notice {
                    Notice::Completed => {
                        row.unseen
                            && !row.agent.as_ref().is_some_and(|token| {
                                app.state::<AgentsState>()
                                    .call_rows
                                    .get()
                                    .is_some_and(|lookup| lookup(token).is_some())
                            })
                    }
                    Notice::Failed => row.unseen,
                    Notice::NeedsInput => true,
                });
                let current = Observation::from(row.as_ref());
                if current.stale {
                    if let Some(last) = self.known.get_mut(&row.key) {
                        last.stale = true;
                    }
                    return;
                }
                let last = self.known.insert(row.key.clone(), current);
                let notice = NoticeKey::Managed(row.key.clone());
                let mut s = notices.lock();
                let now = notices.started.elapsed();
                let Some((due, kind)) =
                    current.deadline(last, &mut s.gate, now, &notice, kind, row.unseen)
                else {
                    return;
                };
                if let Some((t, _)) = self.timers.remove(&row.key) {
                    t.abort();
                }
                let handle = app.clone();
                let key = row.key.clone();
                let project = row.project.clone();
                let failed = kind == Notice::Failed;
                let last = failed.then(|| row.as_ref().clone());
                self.timers.insert(
                    row.key.clone(),
                    (
                        tokio::spawn(async move {
                            tokio::time::sleep(due.saturating_sub(now)).await;
                            deliver(handle, key, project, last, current, show).await;
                        }),
                        failed,
                    ),
                );
            }
        }
    }
}

/// What a pending notice of an observed run was decided on.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Found {
    session: SessionId,
    status: Observation,
    /// The request and serial a restore showed ([`ObservedRun::restored`]).
    restored: Option<(u64, u64)>,
}

impl From<&ObservedRun> for Found {
    fn from(row: &ObservedRun) -> Self {
        Self {
            session: row.session,
            status: Observation {
                activity: settled(row.status.activity),
                serial: row.status.result_serial,
                request: row.request,
                stale: row.status.stale,
            },
            restored: row.restored,
        }
    }
}

/// Follows the observed runs as [`Watcher`] follows the managed rows.
#[derive(Default)]
struct ObservedWatcher {
    /// Each run as it was last read while its evidence was current.
    known: HashMap<ObservationId, Found>,
    /// The last change the snapshot read last includes.
    watermark: u64,
    timers: HashMap<ObservationId, tokio::task::JoinHandle<()>>,
}

impl ObservedWatcher {
    /// Takes the runs as they are, with no notice: at the start, and after
    /// changes were lost.
    fn reload<R: Runtime>(&mut self, app: &AppHandle<R>, hub: &Arc<dyn Observations>) {
        for (_, timer) in self.timers.drain() {
            timer.abort();
        }
        let snapshot = hub.snapshot();
        self.watermark = snapshot.watermark;
        let snapshot: HashMap<_, _> = snapshot
            .rows
            .iter()
            .map(|row| (row.id, Found::from(row)))
            .collect();
        let notices = app.state::<AgentNotices>();
        let mut device = notices.lock();
        device.pending_runs.clear();
        for (id, last) in &self.known {
            let notice = NoticeKey::Observed(last.session);
            if snapshot.contains_key(id) {
                device.gate.seen(&notice);
            } else {
                device.gate.remove(&notice);
            }
        }
        self.known = snapshot;
    }

    /// Runs inside the runtime: a pending notice is a task on it.
    fn observe<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        hub: &Arc<dyn Observations>,
        item: StreamItem,
        show: impl FnOnce(&AppHandle<R>, &AgentNotification) + Send + 'static,
    ) {
        let StreamItem::Change(change) = item else {
            self.reload(app, hub);
            return;
        };
        // A lagged stream goes on with changes the new snapshot already has.
        if change.seq <= self.watermark {
            return;
        }
        match change.kind {
            ChangeKind::Upsert(row) => self.upsert(app, &row, show),
            ChangeKind::Removed(id) => {
                if let Some(last) = self.known.remove(&id) {
                    let notices = app.state::<AgentNotices>();
                    let mut device = notices.lock();
                    let key = NoticeKey::Observed(last.session);
                    if let Some(timer) = self.timers.remove(&id) {
                        if matches!(device.gate.pending(&key), Some((_, Notice::Failed)))
                            && !timer.is_finished()
                        {
                            return;
                        }
                        timer.abort();
                    }
                    if device.pending_for_another_run(last.session, id) {
                        return;
                    }
                    device.pending_runs.remove(&last.session);
                    device.gate.remove(&key);
                }
            }
            ChangeKind::Badge { .. } => {}
        }
    }

    fn upsert<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        row: &ObservedRun,
        show: impl FnOnce(&AppHandle<R>, &AgentNotification) + Send + 'static,
    ) {
        let notices = app.state::<AgentNotices>();
        let found = Found::from(row);
        let current = found.status;
        if current.stale {
            if let Some(last) = self.known.get_mut(&row.id) {
                last.status.stale = true;
            }
            return;
        }
        let notice = NoticeKey::Observed(row.session);
        let mut s = notices.lock();
        let last = self.known.insert(row.id, found);
        if let Some(old) = last.filter(|old| old.session != row.session) {
            s.pending_runs.remove(&old.session);
            s.gate.remove(&NoticeKey::Observed(old.session));
        }
        // A run can be found with a result: it starts at what the CLI said,
        // or at what the restore of its terminal showed, which is old news.
        let last = last.map(|old| old.status);
        let (request, serial) = last
            .map(|l| (l.request, l.serial))
            .or(found.restored)
            .unwrap_or((0, 0));
        let news = found.restored != Some((current.request, current.serial));
        let finished = news && serial != current.serial;
        let asks = news
            && current.activity.needs_input()
            && ((last.is_none() && found.restored.is_none()) || request != current.request);
        let kind = if asks {
            Some(Notice::NeedsInput)
        } else if finished && !current.activity.is_working() {
            row.status
                .result
                .and_then(result_notice)
                .filter(|_| row.unseen())
        } else {
            None
        };
        if kind.is_none() && s.pending_for_another_run(row.session, row.id) {
            return;
        }
        let now = notices.started.elapsed();
        let Some((due, kind)) =
            current.deadline(last, &mut s.gate, now, &notice, kind, row.unseen())
        else {
            return;
        };
        let handle = app.clone();
        let id = row.id;
        s.pending_runs.insert(row.session, (id, found));
        let last = (kind == Notice::Failed).then(|| ObservedRunView::from(row));
        let task = tokio::spawn(async move {
            tokio::time::sleep(due.saturating_sub(now)).await;
            deliver_observed(handle, id, found, last, show).await;
        });
        if let Some(old) = self.timers.insert(id, task) {
            old.abort();
        }
    }
}

fn agent_body(cli: &str, host: &str, project: &str) -> String {
    super::notice_text(
        &format!("{cli} \u{b7} {host} / {project}"),
        120,
        cfg!(target_os = "linux"),
    )
}

fn enabled(book: &tauminus_app::settings::SettingsBook, id: &str, host: Option<&HostId>) -> bool {
    matches!(book.get(id, host), Ok((Value::Bool(true), _)))
}

/// `last`: the row a Failed was decided on, which is told even when the
/// agent was removed meanwhile, and only then.
async fn deliver<R: Runtime>(
    app: AppHandle<R>,
    key: SessionKey,
    project_id: Option<ProjectId>,
    last: Option<AgentRow>,
    witness: Observation,
    show: impl FnOnce(&AppHandle<R>, &AgentNotification) + Send + 'static,
) {
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let settings = app.state::<Settings>();
        let Ok(book) = settings.book() else {
            return;
        };
        let notices = app.state::<AgentNotices>();
        let mut device = notices.lock();
        let live = app.state::<AgentsState>().sessions.row(&key);
        let removed = live.is_none();
        let Some(row) = live.or(last) else {
            return;
        };
        if row.project != project_id || Observation::from(&row) != witness {
            return;
        }
        let saved_host = match &key.host {
            HostRef::Saved(id) => Some(id),
            HostRef::Local => None,
        };
        let notice = NoticeKey::Managed(key.clone());
        let kind = device.gate.take(
            notices.started.elapsed(),
            &notice,
            project_id.as_ref(),
            |kind| {
                (!matches!(kind, Notice::Completed | Notice::Failed) || row.unseen)
                    && tauminus_app::notify::permitted(book, kind.setting(), saved_host)
            },
        );
        // The removal left the session to this delivery.
        if removed {
            device.gate.remove(&notice);
        }
        drop(device);
        let Some(kind) = kind else {
            return;
        };
        let sound = enabled(book, "notify.sound", None);
        show(
            &app,
            &AgentNotification {
                host: saved_host.cloned(),
                target: NoticeTarget::Agent(key),
                cli: row.cli,
                project: project_id,
                kind,
                sound,
            },
        );
    })
    .await
    {
        tracing::warn!(%error, "agent notification delivery task failed");
    }
}

async fn deliver_observed<R: Runtime>(
    app: AppHandle<R>,
    id: ObservationId,
    witness: Found,
    last: Option<ObservedRunView>,
    show: impl FnOnce(&AppHandle<R>, &AgentNotification) + Send + 'static,
) {
    let sessions = app.state::<Arc<SessionManager>>();
    let project = sessions.notice_project(witness.session).await;
    if let Err(error) = tokio::task::spawn_blocking(move || {
        let settings = app.state::<Settings>();
        let Ok(book) = settings.book() else {
            return;
        };
        let notices = app.state::<AgentNotices>();
        let meta = app.state::<Arc<SessionManager>>().meta(witness.session);
        let key = NoticeKey::Observed(witness.session);
        let mut device = notices.lock();
        if device.pending_runs.get(&witness.session) != Some(&(id, witness)) {
            return;
        }
        let (Ok(project), Ok(meta)) = (project, meta) else {
            device.pending_runs.remove(&witness.session);
            device.gate.remove(&key);
            return;
        };
        let host = meta.saved_host().cloned();
        let live = observed_run(&app, id);
        let target = match (&live, last) {
            (Some(row), _) if Found::from(row) == witness => ObservedRunView::from(row),
            (None, Some(run)) => run,
            _ => return,
        };
        device.pending_runs.remove(&witness.session);
        let now = notices.started.elapsed();
        let kind = device.gate.take(now, &key, project.as_ref(), |kind| {
            (kind == Notice::NeedsInput || live.as_ref().is_none_or(ObservedRun::unseen))
                && tauminus_app::notify::permitted(book, kind.setting(), host.as_ref())
        });
        if live.is_none() {
            device.gate.remove(&key);
        }
        let Some(kind) = kind else {
            return;
        };
        let deadline = device.gate.cooldown(&key);
        drop(device);
        // A run can end at a prompt with no further event when the pane closes.
        if let Some(deadline) = deadline {
            let state = Arc::clone(&notices.state);
            let until = notices.started + deadline;
            tokio::spawn(async move {
                tokio::time::sleep_until(until).await;
                let mut device = state.lock().unwrap_or_else(PoisonError::into_inner);
                device.gate.expire(&key, deadline);
            });
        }
        let sound = enabled(book, "notify.sound", None);
        // A run that is gone, as after a failure, has no CLI to name.
        let cli = live
            .as_ref()
            .and_then(|row| AgentCli::from_id(row.status.cli.as_str()));
        show(
            &app,
            &AgentNotification {
                host,
                target: NoticeTarget::Observed(target),
                cli,
                project,
                kind,
                sound,
            },
        );
    })
    .await
    {
        tracing::warn!(%error, "agent notification delivery task failed");
    }
}

fn observed_run<R: Runtime>(app: &AppHandle<R>, id: ObservationId) -> Option<ObservedRun> {
    let snapshot = app.state::<ObservedAgents>().observations().snapshot();
    snapshot.rows.into_iter().find(|row| row.id == id)
}

/// Which observed run a notice is for: its id and the generation it showed
/// under, as the view's focus takes them.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ObservedRunView {
    pub(crate) observation_id: String,
    pub(crate) generation: u32,
}

impl From<&ObservedRun> for ObservedRunView {
    fn from(row: &ObservedRun) -> Self {
        Self {
            observation_id: crate::observed_agents::observation_id(row.id),
            generation: u32::try_from(row.generation.get()).unwrap_or(u32::MAX),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NoticeTarget {
    Agent(SessionKey),
    Observed(ObservedRunView),
}

struct AgentNotification {
    /// The saved host the agent's terminal is on.
    host: Option<HostId>,
    target: NoticeTarget,
    cli: Option<AgentCli>,
    project: Option<ProjectId>,
    kind: Notice,
    sound: bool,
}

fn notice_body<R: Runtime>(app: &AppHandle<R>, notice: &AgentNotification) -> String {
    let host = super::host_label(app, notice.host.as_ref());
    let project = notice
        .project
        .as_ref()
        .and_then(|id| app.state::<ProjectsState>().projects().ok()?.label(id))
        .map_or_else(
            || "Unassigned".to_owned(),
            |label| label.as_str().to_owned(),
        );
    let cli = notice.cli.map_or("Agent", AgentCli::name);
    agent_body(cli, &host, &project)
}

fn show_native<R: Runtime>(app: &AppHandle<R>, notice: &AgentNotification) {
    let body = notice_body(app, notice);
    let title = format!("Tauminus - {}", notice.kind.label());
    let target = app.state::<AgentNotices>().click(&notice.target);
    if let Err(error) = super::activity::show(app, &title, &body, notice.sound, Some(&target)) {
        tracing::warn!(%error, "could not show agent notification");
    }
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum Clicked {
    Agent(AgentKeyView),
    Observed(ObservedClick),
}

#[derive(Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ObservedClick {
    launch: String,
    #[serde(flatten)]
    run: ObservedRunView,
}

impl AgentNotices {
    fn click(&self, target: &NoticeTarget) -> Clicked {
        match target {
            NoticeTarget::Agent(key) => Clicked::Agent(AgentKeyView::from(key)),
            NoticeTarget::Observed(run) => Clicked::Observed(ObservedClick {
                launch: self.launch.clone(),
                run: run.clone(),
            }),
        }
    }
}

fn opened(action: &tauri_plugin_notification::ActionPerformed) -> Option<Clicked> {
    if action.action_id() != "tap" {
        return None;
    }
    let extra = action.notification()?.extra();
    if let Some(key) = extra.get("agentSession") {
        return serde_json::from_value(key.clone()).ok().map(Clicked::Agent);
    }
    let run = extra.get("observedRun")?;
    serde_json::from_value(run.clone())
        .ok()
        .map(Clicked::Observed)
}

pub(crate) fn listen<R: Runtime>(app: &AppHandle<R>) -> tauri_plugin_notification::Result<()> {
    use tauri_plugin_notification::NotificationExt as _;
    let handle = app.clone();
    #[cfg(target_os = "macos")]
    {
        let handle = handle.clone();
        let settings = app.state::<Settings>();
        let on = settings
            .book()
            .is_ok_and(|book| enabled(book, "notify.os", None));
        super::mac::listen(on, move |target| activate_click(&handle, target));
    }
    app.notification().on_action(move |action| {
        if let Some(target) = opened(action) {
            activate_click(&handle, target);
        }
    })
}

fn activate_click<R: Runtime>(app: &AppHandle<R>, target: Clicked) {
    match target {
        Clicked::Agent(key) => activate_session(app, key),
        Clicked::Observed(click) => {
            if click.launch == app.state::<AgentNotices>().launch {
                activate_observed(app, click);
            }
        }
    }
}

pub(crate) fn activate_session<R: Runtime>(app: &AppHandle<R>, key: AgentKeyView) {
    activate(app, move |app| {
        let session = SessionKey::try_from(key.clone()).ok()?;
        // A kept agent still has a row while its terminal is disconnected.
        app.state::<AgentsState>()
            .sessions
            .is_agent(&session)
            .then_some(Clicked::Agent(key))
    });
}

/// Brings the app forward, and focuses the run's pane only while that run is
/// there: a run that ended or was replaced has another id or none.
fn activate_observed<R: Runtime>(app: &AppHandle<R>, click: ObservedClick) {
    activate(app, move |app| {
        let rows = app.state::<ObservedAgents>().observations().snapshot().rows;
        rows.iter()
            .map(ObservedRunView::from)
            .any(|now| {
                now.observation_id == click.run.observation_id
                    && now.generation >= click.run.generation
            })
            .then_some(Clicked::Observed(click))
    });
}

fn activate<R: Runtime>(
    app: &AppHandle<R>,
    target: impl FnOnce(&AppHandle<R>) -> Option<Clicked> + Send + 'static,
) {
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        if let Some(target) = target(&handle) {
            crate::lifecycle::restore_main_window(&handle);
            let lifecycle = handle.state::<crate::lifecycle::LifecycleState>();
            match target {
                Clicked::Agent(key) => lifecycle.open_agent_notice(key),
                Clicked::Observed(click) => {
                    lifecycle.open_observed_notice(click.run.observation_id, click.run.generation);
                }
            }
        }
    }) {
        tracing::warn!(%error, "could not activate the agent notification on the main thread");
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Arc;
    use tauminus_app::agents::AgentList;
    use tauminus_app::observer::ObservationStream;
    use tauminus_app::observer::fake::{FakeProducer, identity, status};
    use tauminus_app::ports::{
        ConnectionInstance, PaneBinding, PaneSignal, RunGeneration, TerminalEvent,
    };
    use tauminus_domain::agent_status::{
        Evidence, ExitCause, HostTime, InputKind, ProcessReport, ScreenReport, Stamp, TurnResult,
    };
    use tauminus_domain::osc_status::{StatusReport, StatusState};
    use tauminus_domain::settings::Scope;

    use crate::agents::{Opened, Quiet, open_agent};
    use crate::hosts::Hosts;

    pub(crate) fn enable_os_notices(app: &tauri::App<tauri::test::MockRuntime>) {
        let settings = app.state::<Settings>();
        tauri::async_runtime::block_on(settings.book().unwrap().write(
            &Scope::App,
            "notify.os",
            Value::Bool(true),
        ))
        .unwrap();
    }

    #[test]
    fn a_delayed_notice_cannot_consume_a_replacement_questions_delivery() {
        use std::sync::mpsc;
        use tauminus_domain::osc_status::AgentQuestion;

        let (app, _scratch) = crate::ipc_tests::app("agent-notice-question-revision");
        enable_os_notices(&app);
        let agents = app.state::<AgentsState>();
        let agent = open_agent(&app, &HostRef::Local, AgentCli::ClaudeCode, None, Quiet);
        let (key, stream) = (agent.key.clone(), agent.session);
        let report = |seq, choice| {
            agents
                .sessions
                .pane(
                    stream,
                    &PaneSignal::Question {
                        evidence: Evidence::Osc7501(
                            Stamp {
                                seq,
                                at: HostTime(100),
                            },
                            StatusState::Blocked(Some(InputKind::Question)),
                        ),
                        question: AgentQuestion {
                            text: "Choose".into(),
                            keys: vec![(choice, "Select".into())],
                        },
                    },
                )
                .unwrap();
            Observation::from(&agents.sessions.row(&key).unwrap())
        };
        let first = report(1, 'y');
        let current = report(2, 'n');
        let notices = app.state::<AgentNotices>();
        let notice = NoticeKey::Managed(key.clone());
        let due = notices
            .lock()
            .gate
            .report(Duration::ZERO, &notice, Notice::NeedsInput)
            .unwrap();
        tauri::async_runtime::block_on(async {
            tokio::time::sleep(due.saturating_sub(notices.started.elapsed())).await;
        });
        let (shown, displays) = mpsc::channel();
        for (witness, expected) in [
            (first, None),
            (
                current,
                Some((Some(AgentCli::ClaudeCode), Notice::NeedsInput)),
            ),
        ] {
            let shown = shown.clone();
            tauri::async_runtime::block_on(deliver(
                app.handle().clone(),
                key.clone(),
                None,
                None,
                witness,
                move |_, notice| {
                    shown.send((notice.cli, notice.kind)).unwrap();
                },
            ));
            assert_eq!(displays.try_recv().ok(), expected);
        }
    }

    /// Schedule a candidate, then let the test run the real delivery check after Stop.
    pub(crate) fn pending_notice(
        app: &tauri::App<tauri::test::MockRuntime>,
        key: SessionKey,
    ) -> impl FnOnce() -> Option<Notice> {
        let row = app.state::<AgentsState>().sessions.row(&key).unwrap();
        let witness = Observation::from(&row);
        let notices = app.state::<AgentNotices>();
        let now = notices.started.elapsed();
        assert_eq!(
            notices
                .lock()
                .gate
                .report(now, &NoticeKey::Managed(key.clone()), Notice::NeedsInput),
            Some(now)
        );
        let app = app.handle().clone();
        move || {
            let (tx, rx) = std::sync::mpsc::channel();
            tauri::async_runtime::block_on(deliver(
                app,
                key,
                row.project,
                None,
                witness,
                move |_, notice| {
                    tx.send(notice.kind).unwrap();
                },
            ));
            rx.try_recv().ok()
        }
    }

    fn report(
        app: &tauri::App<tauri::test::MockRuntime>,
        agent: &Opened,
        seq: u64,
        state: StatusState,
    ) {
        app.state::<AgentsState>()
            .sessions
            .pane(
                agent.session,
                &PaneSignal::Evidence {
                    evidence: Evidence::Osc7501(
                        Stamp {
                            seq,
                            at: HostTime(seq),
                        },
                        state,
                    ),
                    rule: None,
                },
            )
            .unwrap();
    }

    #[test]
    fn quiet_mode_keeps_the_needs_input_mark_and_only_suppresses_native_display() {
        use std::sync::mpsc;

        let (app, _scratch) = crate::ipc_tests::app("quiet-agent-mark");
        enable_os_notices(&app);
        let sessions = &app.state::<AgentsState>().sessions;
        let shown = Arc::new(Mutex::new(Vec::new()));
        let (marks_tx, marks) = mpsc::channel();
        let channel = tauri::ipc::Channel::new(move |body| {
            let tauri::ipc::InvokeResponseBody::Json(text) = body else {
                panic!("expected a list event")
            };
            marks_tx
                .send(serde_json::from_str::<serde_json::Value>(&text).unwrap())
                .unwrap();
            Ok(())
        });
        crate::agents::agent_list(app.state(), channel).unwrap();
        let timeout = Duration::from_secs(5);
        assert_eq!(marks.recv_timeout(timeout).unwrap()["kind"], "rows");

        let mut list = sessions.subscribe();
        let mut watcher = Watcher::default();
        let next = |watcher: &mut Watcher, list: &mut AgentList| {
            let event = tauri::async_runtime::block_on(async {
                tokio::time::timeout(timeout, list.next())
                    .await
                    .unwrap()
                    .unwrap()
            });
            let shown = Arc::clone(&shown);
            // A pending notice is a task of the runtime.
            tauri::async_runtime::block_on(async {
                watcher.observe(app.handle(), event, move |_, notice| {
                    shown
                        .lock()
                        .unwrap()
                        .push((notice.target.clone(), notice.kind));
                });
            });
        };
        next(&mut watcher, &mut list);
        for quiet in [true, false] {
            let settings = app.state::<Settings>();
            tauri::async_runtime::block_on(settings.book().unwrap().write(
                &Scope::App,
                "notify.quiet",
                Value::Bool(quiet),
            ))
            .unwrap();
            let agent = open_agent(&app, &HostRef::Local, AgentCli::ClaudeCode, None, Quiet);
            let key = agent.key.clone();
            // The launch and its terminal are two changes.
            let mut change = || marks.recv_timeout(timeout).unwrap();
            let before = std::iter::repeat_with(&mut change)
                .find(|mark| mark["row"]["attached"] == true)
                .unwrap();
            assert_ne!(before["row"]["activity"], "needsInput");

            let asks = StatusState::Blocked(Some(InputKind::Permission));
            report(&app, &agent, 1, asks);
            while !watcher.timers.contains_key(&key) {
                next(&mut watcher, &mut list);
            }
            let delivery = watcher
                .timers
                .remove(&key)
                .expect("input schedules a delivery decision")
                .0;
            tauri::async_runtime::block_on(async {
                tokio::time::timeout(timeout, delivery)
                    .await
                    .unwrap()
                    .unwrap();
            });

            let update = marks.recv_timeout(timeout).unwrap();
            assert_eq!(update["attention"], "needsInput");
            let row = &update["row"];
            let view = AgentKeyView::from(&key);
            assert_eq!(row["key"], serde_json::to_value(&view).unwrap());
            assert_eq!(row["activity"], "needsInput");
            assert_eq!(row["inputKind"], "permission");
            assert_eq!(row["stale"], false);
            let displayed = shown.lock().unwrap();
            if quiet {
                assert!(displayed.is_empty());
            } else {
                assert_eq!(
                    displayed.as_slice(),
                    [(NoticeTarget::Agent(key.clone()), Notice::NeedsInput)]
                );
            }
        }
    }

    #[test]
    fn only_the_acknowledged_result_cancels_the_pending_notice() {
        let (app, _scratch) = crate::ipc_tests::app("agent-notice-observed-result");
        let agents = app.state::<AgentsState>();
        let agent = open_agent(&app, &HostRef::Local, AgentCli::ClaudeCode, None, Quiet);
        let key = agent.key.clone();
        report(&app, &agent, 1, StatusState::Working);
        report(&app, &agent, 2, StatusState::Done);
        let serial = agents.sessions.row(&key).unwrap().state.result_serial();
        assert!(serial > 0);
        let notices = app.state::<AgentNotices>();
        let other = open_agent(&app, &HostRef::Local, AgentCli::ClaudeCode, None, Quiet);
        let notice = NoticeKey::Managed(key.clone());
        let due = notices
            .lock()
            .gate
            .report(Duration::ZERO, &notice, Notice::Completed)
            .unwrap();
        crate::agents::agent_seen(
            app.state(),
            app.state(),
            AgentKeyView::from(&other.key),
            Some(crate::layout::PaneLayoutClass::Desktop),
            Some("0".into()),
        )
        .unwrap();
        assert_eq!(
            notices.lock().gate.take(due, &notice, None, |_| true),
            Some(Notice::Completed)
        );
        for (at, observed, expected) in [
            (10, Some(serial - 1), Some(Notice::Completed)),
            (20, Some(serial), None),
            (30, None, None),
        ] {
            let due = notices
                .lock()
                .gate
                .report(Duration::from_secs(at), &notice, Notice::Completed)
                .unwrap();
            crate::agents::agent_seen(
                app.state(),
                app.state(),
                AgentKeyView::from(&key),
                Some(crate::layout::PaneLayoutClass::Phone),
                observed.map(|value| value.to_string()),
            )
            .unwrap();
            assert_eq!(
                notices.lock().gate.take(due, &notice, None, |_| true),
                expected
            );
        }
    }

    #[test]
    fn only_an_agent_notification_tap_returns_the_session_from_the_plugin() {
        let view = AgentKeyView {
            host_id: Some("web".into()),
            instance: "plain:0123456789abcdef0123456789abcdef".into(),
            runtime_id: "pty".into(),
        };
        let read = |action, extra| {
            let event = serde_json::from_value(serde_json::json!({
                "actionId": action, "notification": { "id": 7, "extra": extra },
            }))
            .unwrap();
            opened(&event)
        };
        assert_eq!(
            read("tap", serde_json::json!({"agentSession": view})),
            Some(Clicked::Agent(view.clone()))
        );
        assert_eq!(
            read("dismiss", serde_json::json!({"agentSession": view})),
            None
        );
        assert_eq!(read("tap", serde_json::json!({})), None);
        assert_eq!(
            read("tap", serde_json::json!({"agentSession": "invalid"})),
            None
        );
    }

    #[test]
    fn os_body_contains_only_the_cli_host_and_project_names() {
        assert_eq!(
            agent_body("Codex", "This computer", "shop"),
            "Codex \u{b7} This computer / shop"
        );
        assert_eq!(
            agent_body("Open\nCode", "workers\nwest", "Build\r\n\u{202e}log"),
            "Open Code \u{b7} workers west / Build log"
        );
    }

    /// A notice shown, and the project it names.
    type Told = (NoticeTarget, Notice, Option<ProjectId>);

    type Terminal = (
        tokio::sync::mpsc::Sender<TerminalEvent>,
        tokio::sync::mpsc::Receiver<tauminus_app::ports::TerminalInput>,
    );

    /// Both watchers over one app, on a paused clock the test drives.
    struct Desk {
        app: tauri::App<tauri::test::MockRuntime>,
        producer: FakeProducer,
        list: AgentList,
        stream: ObservationStream,
        managed: Watcher,
        observed: ObservedWatcher,
        shown: Arc<Mutex<Vec<Told>>>,
        bodies: Arc<Mutex<Vec<String>>>,
        terminals: Mutex<Vec<Terminal>>,
        _scratch: crate::ipc_tests::Scratch,
    }

    /// A click on the notice this launch showed for `run`.
    fn open_run(desk: &Desk, run: ObservedRunView) {
        let notices = desk.app.state::<AgentNotices>();
        activate_click(
            desk.app.handle(),
            notices.click(&NoticeTarget::Observed(run)),
        );
    }

    /// The desk and the runtime with the paused clock. Agents are opened
    /// before the runtime is entered, as their helpers block on the app's.
    fn desk(name: &str) -> (Desk, tokio::runtime::Runtime) {
        seeded_desk(name, |_| {})
    }

    fn seeded_desk(
        name: &str,
        seed: impl FnOnce(&std::path::Path),
    ) -> (Desk, tokio::runtime::Runtime) {
        let producer = FakeProducer::new();
        let builder = tauri::test::mock_builder().manage(ObservedAgents::new(producer.hub.clone()));
        let (app, scratch) = crate::ipc_tests::app_with_builder(name, seed, builder);
        enable_os_notices(&app);
        write(&app, "notify.completed", true);
        let list = app.state::<AgentsState>().sessions.subscribe();
        let stream = producer.hub.subscribe();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let desk = Desk {
            app,
            producer,
            list,
            stream,
            managed: Watcher::default(),
            observed: ObservedWatcher::default(),
            shown: Arc::default(),
            bodies: Arc::default(),
            terminals: Mutex::default(),
            _scratch: scratch,
        };
        (desk, runtime)
    }

    fn write_in(app: &tauri::App<tauri::test::MockRuntime>, scope: &Scope, id: &str, value: bool) {
        let settings = app.state::<Settings>();
        tauri::async_runtime::block_on(settings.book().unwrap().write(
            scope,
            id,
            Value::Bool(value),
        ))
        .unwrap();
    }

    fn write(app: &tauri::App<tauri::test::MockRuntime>, id: &str, value: bool) {
        write_in(app, &Scope::App, id, value);
    }

    impl Desk {
        fn show(
            &self,
        ) -> impl FnOnce(&AppHandle<tauri::test::MockRuntime>, &AgentNotification) + Send + 'static
        {
            let shown = Arc::clone(&self.shown);
            let bodies = Arc::clone(&self.bodies);
            move |app, notice| {
                bodies.lock().unwrap().push(notice_body(app, notice));
                shown.lock().unwrap().push((
                    notice.target.clone(),
                    notice.kind,
                    notice.project.clone(),
                ));
            }
        }

        fn bodies(&self) -> Vec<String> {
            std::mem::take(&mut *self.bodies.lock().unwrap())
        }

        /// Gives both watchers every change waiting for them.
        async fn pump(&mut self) {
            while let Ok(Some(event)) = tokio::time::timeout(Duration::ZERO, self.list.next()).await
            {
                let show = self.show();
                self.managed.observe(self.app.handle(), event, show);
            }
            let hub = self.app.state::<ObservedAgents>().observations();
            while let Some(item) = self.stream.try_next() {
                let show = self.show();
                self.observed.observe(self.app.handle(), &hub, item, show);
            }
        }

        /// What was shown up to `ms` milliseconds from now, since last asked.
        async fn after(&mut self, ms: u64) -> Vec<(NoticeTarget, Notice)> {
            let told = self.told(ms).await;
            told.into_iter()
                .map(|(target, kind, _)| (target, kind))
                .collect()
        }

        /// As [`after`](Self::after), with the project each notice names.
        async fn told(&mut self, ms: u64) -> Vec<Told> {
            self.pump().await;
            tokio::time::sleep(Duration::from_millis(ms)).await;
            std::mem::take(&mut *self.shown.lock().unwrap())
        }

        fn say(&self, agent: &Opened, seq: u64, state: StatusState) {
            report(&self.app, agent, seq, state);
        }

        /// A report of the observed Codex in `session`, process `session`.
        fn run_says(&self, session: u64, generation: RunGeneration, seq: u64, state: StatusState) {
            let report = StatusReport {
                state,
                question: None,
                app: Some("codex".to_owned()),
                id: None,
            };
            let pid = u32::try_from(session).unwrap();
            self.producer
                .status_report(session, generation, pid, &report, seq)
                .unwrap();
        }

        fn local(&self, session: u64) {
            let id = SessionId::new(session.into());
            let sessions = self.app.state::<Arc<SessionManager>>();
            if sessions.meta(id).is_err() {
                let terminal = local_terminal(&sessions, id);
                sessions.set_project(id, None);
                self.terminals.lock().unwrap().push(terminal);
            }
        }

        /// A Codex found in local session `session`.
        fn find(&self, session: u64) -> (ObservationId, RunGeneration) {
            self.local(session);
            let generation = self.producer.attach(session);
            let pid = u32::try_from(session).unwrap();
            let id = self
                .producer
                .found(session, generation, "codex", pid)
                .unwrap();
            (id, generation)
        }

        fn run(&self, id: ObservationId) -> NoticeTarget {
            let row = observed_run(self.app.handle(), id).unwrap();
            NoticeTarget::Observed(ObservedRunView::from(&row))
        }

        /// The managed agent's terminal from before this run is restored
        /// showing `state`.
        fn restore(&self, agent: &Opened, seq: u64, state: StatusState) {
            let sessions = &self.app.state::<AgentsState>().sessions;
            sessions
                .pane(agent.session, &PaneSignal::Restore(true))
                .unwrap();
            report(&self.app, agent, seq, state);
            sessions
                .pane(agent.session, &PaneSignal::Restore(false))
                .unwrap();
        }

        /// The terminal of the observed Codex in `session` is restored
        /// showing `state`, and `then` is said in the same batch, after it.
        fn run_restores(
            &self,
            session: u64,
            generation: RunGeneration,
            state: StatusState,
            then: Option<StatusState>,
        ) {
            let pid = u32::try_from(session).unwrap();
            let report = |seq, state| {
                let report = StatusReport {
                    state,
                    question: None,
                    app: Some("codex".to_owned()),
                    id: None,
                };
                let stamp = Stamp {
                    seq,
                    at: HostTime(seq),
                };
                (report, stamp)
            };
            self.producer.hub.batch(|b| {
                let id = SessionId::new(session.into());
                let (restored, stamp) = report(1, state);
                b.status_report(id, generation, identity(pid), &restored, stamp)
                    .unwrap();
                b.restored(id, generation, identity(pid)).unwrap();
                if let Some(state) = then {
                    let (later, stamp) = report(2, state);
                    b.status_report(id, generation, identity(pid), &later, stamp)
                        .unwrap();
                }
            });
        }
    }

    /// The agent's process is killed by a signal nobody sent through the app.
    fn stop(desk: &Desk, agent: &Opened) {
        let killed = Evidence::Process(
            Stamp {
                seq: 1,
                at: HostTime(9),
            },
            ProcessReport::Exited(ExitCause::Signal { signal: 9 }),
        );
        let signal = PaneSignal::Evidence {
            evidence: killed,
            rule: None,
        };
        let sessions = &desk.app.state::<AgentsState>().sessions;
        sessions.pane(agent.session, &signal).unwrap();
    }

    fn agent_target(agent: &Opened) -> NoticeTarget {
        NoticeTarget::Agent(agent.key.clone())
    }

    fn quiet_agent(desk: &Desk) -> Opened {
        open_agent(
            &desk.app,
            &HostRef::Local,
            AgentCli::ClaudeCode,
            None,
            Quiet,
        )
    }

    #[test]
    fn worker_done_is_silent_but_input_and_failure_still_notify() {
        use tauminus_domain::agent_call::AgentNode;
        let (mut desk, runtime) = desk("worker-notices");
        let worker = quiet_agent(&desk);
        let agents = desk.app.state::<AgentsState>();
        let token = agents.sessions.row(&worker.key).unwrap().agent.unwrap();
        let node = AgentNode::new(
            worker.session,
            Some(SessionId::new(1)),
            token,
            AgentCli::ClaudeCode,
            HostRef::Local,
            None,
            false,
        );
        assert!(
            agents
                .call_rows
                .set(Arc::new(move |token| {
                    (token == &node.token)
                        .then(|| crate::agents::AgentCallView::from((&node, None)))
                }))
                .is_ok()
        );
        runtime.block_on(async {
            desk.say(&worker, 1, StatusState::Working);
            desk.say(&worker, 2, StatusState::Done);
            assert_eq!(desk.after(2_000).await, []);
            desk.say(&worker, 3, StatusState::Working);
            desk.say(
                &worker,
                4,
                StatusState::Blocked(Some(InputKind::Permission)),
            );
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&worker), Notice::NeedsInput)]
            );
            desk.say(&worker, 5, StatusState::Working);
            desk.after(6_000).await;
            desk.say(&worker, 6, StatusState::Error);
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&worker), Notice::Failed)]
            );
        });
    }

    /// Completed and Unconfirmed are a Done after the hold; Failed and
    /// Interrupted are a Failed at once, under the one setting.
    #[test]
    fn each_result_of_a_managed_agent_gives_its_notice_at_its_time() {
        let (mut desk, runtime) = desk("notice-results");
        let agents: Vec<Opened> = (0..4).map(|_| quiet_agent(&desk)).collect();
        runtime.block_on(async {
            for agent in &agents {
                desk.say(agent, 1, StatusState::Working);
            }
            assert_eq!(desk.after(1).await, []);
            for (agent, end) in [
                (&agents[0], StatusState::Done),
                (&agents[1], StatusState::Idle),
            ] {
                desk.say(agent, 2, end);
                assert_eq!(desk.after(1_499).await, [], "{end:?} waits");
                assert_eq!(
                    desk.after(2).await,
                    [(agent_target(agent), Notice::Completed)],
                    "{end:?}"
                );
            }
            desk.say(&agents[2], 2, StatusState::Error);
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&agents[2]), Notice::Failed)]
            );
            stop(&desk, &agents[3]);
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&agents[3]), Notice::Failed)]
            );
            assert_eq!(desk.after(10_000).await, [], "one notice per result");
        });
    }

    #[test]
    fn a_stopped_agent_is_told_by_the_failed_setting_and_a_done_by_its_own() {
        let (mut desk, runtime) = desk("notice-settings");
        write(&desk.app, "notify.failed", false);
        write(&desk.app, "notify.completed", false);
        let stopped = quiet_agent(&desk);
        let done = quiet_agent(&desk);
        runtime.block_on(async {
            desk.say(&stopped, 1, StatusState::Working);
            desk.say(&done, 1, StatusState::Working);
            desk.pump().await;
            stop(&desk, &stopped);
            desk.say(&done, 2, StatusState::Done);
            assert_eq!(desk.after(2_000).await, []);
        });
    }

    #[test]
    fn each_result_of_an_observed_run_gives_its_notice_at_its_time() {
        let (mut desk, runtime) = desk("notice-observed-results");
        runtime.block_on(async {
            for (session, end, kind) in [
                (1, StatusState::Done, Notice::Completed),
                (2, StatusState::Idle, Notice::Completed),
                (3, StatusState::Error, Notice::Failed),
            ] {
                let (id, generation) = desk.find(session);
                desk.run_says(session, generation, 1, StatusState::Working);
                assert_eq!(desk.after(1).await, []);
                desk.run_says(session, generation, 2, end);
                if kind == Notice::Completed {
                    assert_eq!(desk.after(1_499).await, [], "{end:?} waits");
                }
                assert_eq!(desk.after(2).await, [(desk.run(id), kind)], "{end:?}");
            }
            assert_eq!(desk.after(10_000).await, [], "one notice per result");
        });
    }

    #[test]
    fn an_observed_failure_outlives_its_run_but_cannot_focus_a_replacement() {
        use crate::lifecycle::LifecycleState;

        #[derive(Debug, Clone, Copy)]
        enum Case {
            Exited,
            Muted,
            CoolingDown,
            Seen,
            Replaced,
        }
        use Case::{CoolingDown, Exited, Muted, Replaced, Seen};

        let (mut desk, runtime) = desk("notice-exited-codex");
        desk.app.state::<LifecycleState>().set_in_tray(true);
        runtime.block_on(async {
            for (session, case) in (1..).zip([Exited, Muted, CoolingDown, Seen, Replaced]) {
                let (id, generation) = desk.find(session);
                let target = desk.run(id);
                let pid = u32::try_from(session).unwrap();
                let key = NoticeKey::Observed(SessionId::new(session.into()));
                if matches!(case, Muted) {
                    desk.app
                        .state::<AgentNotices>()
                        .lock()
                        .gate
                        .mute(&key, true);
                }
                if matches!(case, CoolingDown) {
                    desk.run_says(session, generation, 1, StatusState::Blocked(None));
                    assert_eq!(
                        desk.after(200).await,
                        [(target.clone(), Notice::NeedsInput)]
                    );
                }
                desk.run_says(session, generation, 2, StatusState::Working);
                desk.run_says(session, generation, 3, StatusState::Error);
                if matches!(case, Seen) {
                    assert!(desk.producer.hub.seen(id, 1).is_some());
                }
                let next = desk.producer.exited(session, generation, pid).unwrap();
                if matches!(case, Replaced) {
                    desk.producer.found(session, next, "codex", pid).unwrap();
                    desk.run_says(session, next, 1, StatusState::Working);
                }
                let expected =
                    matches!(case, Exited | Replaced).then(|| (target.clone(), Notice::Failed));
                assert_eq!(desk.after(1).await, Vec::from_iter(expected), "{case:?}");
                let NoticeTarget::Observed(run) = target else {
                    unreachable!()
                };
                open_run(&desk, run.clone());
                assert!(desk.app.state::<LifecycleState>().in_tray());
                if !matches!(case, Replaced) {
                    desk.producer.found(session, next, "codex", pid).unwrap();
                }
                open_run(&desk, run);
                assert!(desk.app.state::<LifecycleState>().in_tray());
                if matches!(case, Exited | CoolingDown | Replaced) {
                    desk.run_says(session, next, 2, StatusState::Blocked(None));
                }
                assert_eq!(desk.after(10_000).await, [], "mute or cooldown");
            }
        });
    }

    #[test]
    fn a_question_repeated_without_text_keeps_its_notice() {
        use tauminus_domain::osc_status::AgentQuestion;

        let (mut desk, runtime) = desk("notice-question-no-text");
        let agent = quiet_agent(&desk);
        let sessions = Arc::clone(&desk.app.state::<AgentsState>().sessions);
        let asks = StatusState::Blocked(Some(InputKind::Question));
        let question = |seq, text: &str| {
            let stamp = Stamp {
                seq,
                at: HostTime(seq),
            };
            sessions
                .pane(
                    agent.session,
                    &PaneSignal::Question {
                        evidence: Evidence::Osc7501(stamp, asks),
                        question: AgentQuestion {
                            text: text.into(),
                            keys: vec![],
                        },
                    },
                )
                .unwrap();
        };
        runtime.block_on(async {
            question(1, "Continue?");
            desk.say(&agent, 2, asks);
            assert!(sessions.row(&agent.key).unwrap().question.is_none());
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&agent), Notice::NeedsInput)]
            );
            assert_eq!(desk.after(10_000).await, []);
            question(3, "Save?");
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&agent), Notice::NeedsInput)]
            );
            assert_eq!(desk.after(10_000).await, []);
        });
    }

    /// A request is told once, also when the row changes for another reason,
    /// and a repeated working report tells nothing.
    #[test]
    fn a_request_is_told_once() {
        let (mut desk, runtime) = desk("notice-one-request");
        let agent = quiet_agent(&desk);
        runtime.block_on(async {
            let asks = StatusState::Blocked(Some(InputKind::Permission));
            let (id, generation) = desk.find(1);
            desk.say(&agent, 1, asks);
            desk.run_says(1, generation, 1, asks);
            let mut told = desk.after(1).await;
            told.sort_by_key(|(target, _)| matches!(target, NoticeTarget::Observed(_)));
            assert_eq!(
                told,
                [
                    (agent_target(&agent), Notice::NeedsInput),
                    (desk.run(id), Notice::NeedsInput)
                ]
            );
            tokio::time::sleep(Duration::from_secs(10)).await;
            desk.say(&agent, 2, asks);
            desk.run_says(1, generation, 2, asks);
            desk.producer.stale(1, generation).unwrap();
            desk.pump().await;
            desk.producer
                .hub
                .batch(|b| b.mark_fresh(SessionId::new(1), generation, identity(1)))
                .unwrap();
            assert_eq!(desk.after(1).await, []);

            // A turn that ended is told once; a repeated working is no turn.
            desk.say(&agent, 3, StatusState::Working);
            desk.run_says(1, generation, 3, StatusState::Working);
            assert_eq!(desk.after(1).await, []);
            desk.app
                .state::<AgentsState>()
                .sessions
                .pane(
                    agent.session,
                    &PaneSignal::StillWorking(Evidence::Osc7501(
                        Stamp {
                            seq: 4,
                            at: HostTime(4),
                        },
                        StatusState::Working,
                    )),
                )
                .unwrap();
            assert_eq!(desk.after(10_000).await, []);
        });
    }

    /// What a stale run says is kept back, and told once it is current again.
    #[test]
    fn a_request_made_while_a_run_was_stale_is_told_once_it_is_current() {
        let (mut desk, runtime) = desk("notice-stale-request");
        runtime.block_on(async {
            let (id, generation) = desk.find(1);
            desk.run_says(1, generation, 1, StatusState::Working);
            desk.pump().await;
            desk.producer.stale(1, generation).unwrap();
            desk.run_says(1, generation, 2, StatusState::Blocked(None));
            assert_eq!(desk.after(1).await, []);
            desk.producer
                .hub
                .batch(|b| b.mark_fresh(SessionId::new(1), generation, identity(1)))
                .unwrap();
            assert_eq!(desk.after(1).await, [(desk.run(id), Notice::NeedsInput)]);
        });
    }

    /// What happens to a Done while its status is stale.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Meanwhile {
        Recovered,
        StillStale,
        Viewed,
        Replaced,
        WorkingAgain,
    }

    const MEANWHILE: [Meanwhile; 5] = [
        Meanwhile::Recovered,
        Meanwhile::StillStale,
        Meanwhile::Viewed,
        Meanwhile::Replaced,
        Meanwhile::WorkingAgain,
    ];

    #[test]
    fn a_held_done_of_a_managed_agent_is_checked_again_after_a_screen_gap() {
        managed_gap(250);
    }

    #[test]
    fn a_managed_done_waits_past_its_deadline_for_freshness() {
        managed_gap(2_000);
    }

    fn managed_gap(gap: u64) {
        let (mut desk, runtime) = desk(&format!("notice-managed-gap-done-{gap}"));
        let cases: Vec<_> = [StatusState::Done, StatusState::Idle]
            .into_iter()
            .flat_map(|end| MEANWHILE.map(|case| (end, case, quiet_agent(&desk))))
            .collect();
        runtime.block_on(async {
            for (end, case, agent) in &cases {
                let sessions = Arc::clone(&desk.app.state::<AgentsState>().sessions);
                let screen = |signal| sessions.pane(agent.session, &signal).unwrap();
                desk.say(agent, 1, StatusState::Working);
                desk.pump().await;
                desk.say(agent, 2, *end);
                assert_eq!(desk.after(500).await, []);
                screen(PaneSignal::Gap);
                assert_eq!(desk.after(gap).await, []);
                match case {
                    Meanwhile::Recovered | Meanwhile::StillStale => {}
                    Meanwhile::Viewed => crate::agents::agent_seen(
                        desk.app.state(),
                        desk.app.state(),
                        AgentKeyView::from(&agent.key),
                        None,
                        Some("1".into()),
                    )
                    .unwrap(),
                    Meanwhile::Replaced => sessions.remove(&agent.key).unwrap(),
                    Meanwhile::WorkingAgain => desk.say(agent, 3, StatusState::Working),
                }
                if !matches!(case, Meanwhile::StillStale | Meanwhile::Replaced) {
                    screen(PaneSignal::Redrawn);
                }
                if gap == 250 {
                    assert_eq!(desk.after(749).await, [], "{end:?} {case:?}");
                }
                let done = (*case == Meanwhile::Recovered)
                    .then(|| (agent_target(agent), Notice::Completed));
                assert_eq!(
                    desk.after(2).await,
                    Vec::from_iter(done),
                    "{end:?} {case:?}"
                );
                assert_eq!(desk.after(10_000).await, [], "{end:?} {case:?}");
            }
        });
    }

    #[test]
    fn a_held_done_of_an_observed_run_is_checked_again_after_it_was_stale() {
        observed_gap(250);
    }

    #[test]
    fn an_observed_done_waits_past_its_deadline_for_freshness() {
        observed_gap(2_000);
    }

    fn observed_gap(gap: u64) {
        let (mut desk, runtime) = desk(&format!("notice-observed-stale-done-{gap}"));
        let cases = [StatusState::Done, StatusState::Idle]
            .into_iter()
            .flat_map(|end| MEANWHILE.map(|case| (end, case)));
        runtime.block_on(async {
            for (session, (end, case)) in (1..).zip(cases) {
                let (id, generation) = desk.find(session);
                let pid = u32::try_from(session).unwrap();
                desk.run_says(session, generation, 1, StatusState::Working);
                desk.pump().await;
                desk.run_says(session, generation, 2, end);
                assert_eq!(desk.after(500).await, []);
                desk.producer.stale(session, generation).unwrap();
                assert_eq!(desk.after(gap).await, []);
                match case {
                    Meanwhile::Recovered | Meanwhile::StillStale => {}
                    Meanwhile::Viewed => crate::observed_agents::observed_agent_seen(
                        desk.app.state(),
                        desk.app.state(),
                        crate::observed_agents::observation_id(id),
                        "1".into(),
                    )
                    .unwrap(),
                    Meanwhile::Replaced => {
                        let next = desk.producer.exited(session, generation, pid).unwrap();
                        desk.producer.found(session, next, "codex", pid).unwrap();
                    }
                    Meanwhile::WorkingAgain => {
                        desk.run_says(session, generation, 3, StatusState::Working);
                    }
                }
                if !matches!(case, Meanwhile::StillStale | Meanwhile::Replaced) {
                    desk.producer
                        .hub
                        .batch(|b| {
                            b.mark_fresh(SessionId::new(session.into()), generation, identity(pid))
                        })
                        .unwrap();
                }
                if gap == 250 {
                    assert_eq!(desk.after(749).await, [], "{end:?} {case:?}");
                }
                let done =
                    (case == Meanwhile::Recovered).then(|| (desk.run(id), Notice::Completed));
                assert_eq!(
                    desk.after(2).await,
                    Vec::from_iter(done),
                    "{end:?} {case:?}"
                );
                assert_eq!(desk.after(10_000).await, [], "{end:?} {case:?}");
            }
        });
    }

    #[test]
    fn a_report_made_during_a_screen_gap_is_delivered_once_after_the_redraw() {
        let (mut desk, runtime) = desk("notice-managed-gap-report");
        let cases = [
            (
                StatusState::Blocked(Some(InputKind::Permission)),
                Notice::NeedsInput,
            ),
            (StatusState::Error, Notice::Failed),
            (StatusState::Done, Notice::Completed),
        ]
        .map(|(end, kind)| (end, kind, quiet_agent(&desk)));
        runtime.block_on(async {
            for (end, kind, agent) in &cases {
                let sessions = Arc::clone(&desk.app.state::<AgentsState>().sessions);
                let screen = |signal| sessions.pane(agent.session, &signal).unwrap();
                desk.say(agent, 1, StatusState::Working);
                desk.pump().await;
                screen(PaneSignal::Gap);
                desk.say(agent, 2, *end);
                assert_eq!(desk.after(2_000).await, [], "{end:?} while stale");
                screen(PaneSignal::Redrawn);
                if *kind == Notice::Completed {
                    assert_eq!(desk.after(1_499).await, [], "{end:?} waits");
                }
                assert_eq!(
                    desk.after(2).await,
                    [(agent_target(agent), *kind)],
                    "{end:?}"
                );
                desk.pump().await;
                screen(PaneSignal::Gap);
                desk.pump().await;
                screen(PaneSignal::Redrawn);
                assert_eq!(desk.after(10_000).await, [], "{end:?} redrawn again");
            }
        });
    }

    #[test]
    fn a_new_question_of_an_observed_run_is_told_and_a_repeat_is_not() {
        use tauminus_domain::osc_status::AgentQuestion;

        let (mut desk, runtime) = desk("notice-observed-questions");
        runtime.block_on(async {
            let (id, generation) = desk.find(1);
            for (seq, text, told) in [
                (1, "First?", true),
                (2, "First?", false),
                (3, "Second?", true),
            ] {
                let report = StatusReport {
                    state: StatusState::Blocked(Some(InputKind::Question)),
                    question: Some(AgentQuestion {
                        text: text.into(),
                        keys: vec![],
                    }),
                    app: Some("codex".to_owned()),
                    id: None,
                };
                desk.producer
                    .status_report(1, generation, 1, &report, seq)
                    .unwrap();
                let told = told.then(|| (desk.run(id), Notice::NeedsInput));
                assert_eq!(desk.after(6_000).await, Vec::from_iter(told), "{seq}");
            }
        });
    }

    #[test]
    fn a_kept_gemini_screen_only_notifies_for_its_second_question() {
        let (mut desk, runtime) = desk("notice-kept-gemini");
        runtime.block_on(async {
            let hub = desk.app.state::<ObservedAgents>().observations();
            desk.observed.reload(desk.app.handle(), &hub);
            assert_eq!(desk.after(1).await, []);
            desk.local(1);
            let generation = desk.producer.attach(1);
            let id = desk.producer.found(1, generation, "gemini-cli", 1).unwrap();
            let asks = ScreenReport::NeedsInput(None);
            for (seq, report) in [(1, asks), (2, ScreenReport::Working), (3, asks), (4, asks)] {
                let stamp = Stamp {
                    seq,
                    at: HostTime(seq),
                };
                let session = SessionId::new(1);
                desk.producer.hub.batch(|b| {
                    b.screen_report(session, generation, identity(1), report, stamp, None)
                        .unwrap();
                    if seq == 1 {
                        b.restored(session, generation, identity(1)).unwrap();
                    }
                });
                let told = (seq == 3).then(|| (desk.run(id), Notice::NeedsInput));
                assert_eq!(desk.after(6_000).await, Vec::from_iter(told), "{seq}");
            }

            // The first read of another kept pane already shows a different question.
            desk.local(2);
            let generation = desk.producer.attach(2);
            let id = desk.producer.found(2, generation, "gemini-cli", 2).unwrap();
            for seq in [1, 2] {
                let stamp = Stamp {
                    seq,
                    at: HostTime(seq),
                };
                desk.producer.hub.batch(|b| {
                    b.screen_report(
                        SessionId::new(2),
                        generation,
                        identity(2),
                        asks,
                        stamp,
                        None,
                    )
                    .unwrap();
                });
                let told = (seq == 1).then(|| (desk.run(id), Notice::NeedsInput));
                assert_eq!(desk.after(6_000).await, Vec::from_iter(told), "{seq}");
            }
        });
    }

    #[test]
    fn a_question_the_screen_rules_read_is_told_each_time_it_is_asked() {
        let (mut desk, runtime) = desk("notice-observed-screen-question");
        runtime.block_on(async {
            let (id, generation) = desk.find(1);
            let asks = ScreenReport::NeedsInput(Some(InputKind::Permission));
            for (seq, report, told) in [
                (1, ScreenReport::Working, false),
                (2, asks, true),
                (3, asks, false),
                (4, ScreenReport::Working, false),
                (5, asks, true),
            ] {
                let stamp = Stamp {
                    seq,
                    at: HostTime(seq),
                };
                let session = SessionId::new(1);
                desk.producer
                    .hub
                    .batch(|b| {
                        b.screen_report(session, generation, identity(1), report, stamp, None)
                    })
                    .unwrap();
                let told = told.then(|| (desk.run(id), Notice::NeedsInput));
                assert_eq!(desk.after(6_000).await, Vec::from_iter(told), "{seq}");
            }
        });
    }

    /// Looking within the hold drops a Done: by the mark of its serial, or by
    /// selecting its pane.
    #[test]
    fn a_done_seen_within_the_hold_is_dropped() {
        let (mut desk, runtime) = desk("notice-done-seen");
        let agent = quiet_agent(&desk);
        runtime.block_on(async {
            let (id, generation) = desk.find(1);
            desk.say(&agent, 1, StatusState::Working);
            desk.run_says(1, generation, 1, StatusState::Working);
            desk.pump().await;
            desk.say(&agent, 2, StatusState::Done);
            desk.run_says(1, generation, 2, StatusState::Done);
            assert_eq!(desk.after(500).await, []);
            crate::agents::agent_seen(
                desk.app.state(),
                desk.app.state(),
                AgentKeyView::from(&agent.key),
                None,
                Some("1".into()),
            )
            .unwrap();
            crate::observed_agents::observed_agent_seen(
                desk.app.state(),
                desk.app.state(),
                crate::observed_agents::observation_id(id),
                "1".into(),
            )
            .unwrap();
            assert_eq!(desk.after(10_000).await, []);

            // The pane selected, and the window focused.
            let app = desk.app.handle().clone();
            let notices = app.state::<AgentNotices>();
            notices.focus(true);
            agent_notice_pane(desk.app.state(), None, Some(SessionId::new(1).into())).unwrap();
            desk.run_says(1, generation, 3, StatusState::Working);
            desk.pump().await;
            desk.run_says(1, generation, 4, StatusState::Done);
            assert_eq!(desk.after(2_000).await, []);
            desk.run_says(1, generation, 5, StatusState::Working);
            desk.pump().await;
            desk.run_says(1, generation, 6, StatusState::Blocked(None));
            assert_eq!(desk.after(1).await, [], "a request in the selected pane");
            // Away from the window the same pane is told again.
            notices.focus(false);
            desk.run_says(1, generation, 7, StatusState::Working);
            desk.pump().await;
            desk.run_says(1, generation, 8, StatusState::Error);
            assert_eq!(desk.after(1).await, [(desk.run(id), Notice::Failed)]);
        });
    }

    /// Seeing a result drops only its own notice.
    #[test]
    fn only_the_serial_on_show_cancels_a_pending_observed_notice() {
        let (mut desk, runtime) = desk("notice-observed-seen-serial");
        let (id, generation) = runtime.block_on(async {
            let (id, generation) = desk.find(1);
            desk.run_says(1, generation, 1, StatusState::Working);
            desk.run_says(1, generation, 2, StatusState::Done);
            desk.pump().await;
            (id, generation)
        });
        let notices = desk.app.state::<AgentNotices>();
        let notice = NoticeKey::Observed(SessionId::new(1));
        for (at, serial, expected) in [(10, "2", Some(Notice::Completed)), (20, "1", None)] {
            let due = notices
                .lock()
                .gate
                .report(Duration::from_secs(at), &notice, Notice::Completed)
                .unwrap();
            crate::observed_agents::observed_agent_seen(
                desk.app.state(),
                desk.app.state(),
                crate::observed_agents::observation_id(id),
                serial.into(),
            )
            .unwrap();
            assert_eq!(
                notices.lock().gate.take(due, &notice, None, |_| true),
                expected,
                "serial {serial}"
            );
        }
        desk.run_says(1, generation, 3, StatusState::Blocked(None));
        let due = notices
            .lock()
            .gate
            .report(Duration::from_secs(30), &notice, Notice::NeedsInput)
            .unwrap();
        crate::observed_agents::observed_agent_seen(
            desk.app.state(),
            desk.app.state(),
            crate::observed_agents::observation_id(id),
            "1".into(),
        )
        .unwrap();
        assert_eq!(
            notices.lock().gate.take(due, &notice, None, |_| true),
            Some(Notice::NeedsInput)
        );
    }

    #[test]
    fn a_late_seen_mark_leaves_the_next_observed_notice_pending() {
        let (mut desk, runtime) = desk("notice-observed-late-seen");
        runtime.block_on(async {
            let (id, generation) = desk.find(1);
            desk.run_says(1, generation, 1, StatusState::Working);
            desk.run_says(1, generation, 2, StatusState::Done);
            desk.pump().await;
            // Pause the acknowledgement after the hub accepted it.
            let session = desk.producer.hub.seen(id, 1).unwrap();
            desk.run_says(1, generation, 3, StatusState::Working);
            desk.run_says(1, generation, 4, StatusState::Done);
            desk.pump().await;
            let current = observed_run(desk.app.handle(), id).unwrap();
            assert_eq!(current.status.result_serial, 2);
            desk.app.state::<AgentNotices>().observed_seen(
                desk.producer.hub.as_ref(),
                session,
                id,
                1,
            );
            assert_eq!(desk.after(1_501).await, [(desk.run(id), Notice::Completed)]);
        });
    }

    #[test]
    fn a_late_seen_mark_leaves_the_managed_question_queued_before_it() {
        let (mut desk, runtime) = desk("notice-managed-late-seen");
        let agent = quiet_agent(&desk);
        runtime.block_on(async {
            desk.say(&agent, 1, StatusState::Working);
            desk.say(&agent, 2, StatusState::Done);
            desk.pump().await;
            let app = desk.app.handle().clone();
            let sessions = Arc::clone(&app.state::<AgentsState>().sessions);
            let serial = sessions.row(&agent.key).unwrap().state.result_serial();
            // Pause the acknowledgement after its serial was accepted.
            let device = crate::layout::PaneLayoutClass::Desktop.into();
            assert!(sessions.seen_on(&agent.key, device, Some(serial)).unwrap());
            desk.pump().await;
            desk.say(&agent, 3, StatusState::Blocked(Some(InputKind::Permission)));
            // Queue the question's delivery, and resume before it runs.
            let event = desk.list.next().await.unwrap();
            let show = desk.show();
            desk.managed.observe(&app, event, show);
            app.state::<AgentNotices>()
                .managed_seen(&sessions, &agent.key, Some(serial));
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&agent), Notice::NeedsInput)]
            );
            assert_eq!(desk.after(10_000).await, []);
        });
    }

    /// A `clear` makes a finished turn Unknown and an `idle` after it Idle,
    /// with the serial the Done waits on. Each case: the two reports 500 ms
    /// apart, and whether work resumes after them.
    const CLEARED: [([StatusState; 2], bool); 4] = [
        ([StatusState::Clear, StatusState::Idle], false),
        ([StatusState::Done, StatusState::Clear], false),
        ([StatusState::Clear, StatusState::Idle], true),
        ([StatusState::Done, StatusState::Clear], true),
    ];

    #[test]
    fn a_clear_within_the_hold_keeps_one_done_of_a_managed_agent() {
        let (mut desk, runtime) = desk("notice-managed-clear");
        let agents = CLEARED.map(|_| quiet_agent(&desk));
        runtime.block_on(async {
            for (agent, (case @ [end, then], resumes)) in agents.iter().zip(CLEARED) {
                desk.say(agent, 1, StatusState::Working);
                desk.pump().await;
                desk.say(agent, 2, end);
                assert_eq!(desk.after(500).await, []);
                desk.say(agent, 3, then);
                if resumes {
                    desk.pump().await;
                    desk.say(agent, 4, StatusState::Working);
                }
                assert_eq!(desk.after(999).await, []);
                let done = (!resumes).then(|| (agent_target(agent), Notice::Completed));
                assert_eq!(
                    desk.after(2).await,
                    Vec::from_iter(done),
                    "{case:?} {resumes}"
                );
            }
            assert_eq!(desk.after(10_000).await, []);
        });
    }

    #[test]
    fn a_clear_within_the_hold_keeps_one_done_of_an_observed_run() {
        let (mut desk, runtime) = desk("notice-observed-clear");
        runtime.block_on(async {
            for (session, (case @ [end, then], resumes)) in (1..).zip(CLEARED) {
                let (id, generation) = desk.find(session);
                desk.run_says(session, generation, 1, StatusState::Working);
                desk.pump().await;
                desk.run_says(session, generation, 2, end);
                assert_eq!(desk.after(500).await, []);
                desk.run_says(session, generation, 3, then);
                if resumes {
                    desk.pump().await;
                    desk.run_says(session, generation, 4, StatusState::Working);
                }
                assert_eq!(desk.after(999).await, []);
                let done = (!resumes).then(|| (desk.run(id), Notice::Completed));
                assert_eq!(
                    desk.after(2).await,
                    Vec::from_iter(done),
                    "{case:?} {resumes}"
                );
            }
            assert_eq!(desk.after(10_000).await, []);
        });
    }

    #[test]
    fn a_seen_mark_cannot_cancel_the_same_serial_of_a_replacement() {
        let (mut desk, runtime) = desk("notice-replacement-seen");
        runtime.block_on(async {
            let (first, generation) = desk.find(1);
            desk.run_says(1, generation, 1, StatusState::Done);
            desk.pump().await;
            let session = desk.producer.hub.seen(first, 1).unwrap();
            let next = desk.producer.exited(1, generation, 1).unwrap();
            let second = desk.producer.found(1, next, "codex", 1).unwrap();
            desk.run_says(1, next, 1, StatusState::Done);
            desk.pump().await;
            desk.app.state::<AgentNotices>().observed_seen(
                desk.producer.hub.as_ref(),
                session,
                first,
                1,
            );
            assert_eq!(
                desk.after(1_501).await,
                [(desk.run(second), Notice::Completed)]
            );
        });
    }

    #[test]
    fn an_observed_session_stays_quiet_until_five_seconds_after_delivery() {
        let (mut desk, runtime) = desk("notice-observed-replacement");
        runtime.block_on(async {
            let (first, generation) = desk.find(1);
            let asks = StatusState::Blocked(None);
            desk.run_says(1, generation, 1, asks);
            assert_eq!(desk.after(1).await, [(desk.run(first), Notice::NeedsInput)]);
            assert_eq!(desk.after(999).await, []);
            let next = desk.producer.exited(1, generation, 1).unwrap();
            let second = desk.producer.found(1, next, "codex", 1).unwrap();
            assert_ne!(first, second);
            desk.run_says(1, next, 1, asks);
            assert_eq!(desk.after(1).await, [], "the replacement at one second");
            desk.run_says(1, next, 2, StatusState::Working);
            assert_eq!(desk.after(4_001).await, []);
            desk.run_says(1, next, 3, asks);
            assert_eq!(
                desk.after(1).await,
                [(desk.run(second), Notice::NeedsInput)]
            );
        });
    }

    #[test]
    fn a_retired_session_expires_without_another_report() {
        let (mut desk, runtime) = desk("notice-observed-retired");
        runtime.block_on(async {
            let (id, generation) = desk.find(1);
            desk.run_says(1, generation, 1, StatusState::Blocked(None));
            assert_eq!(desk.after(1).await, [(desk.run(id), Notice::NeedsInput)]);
            desk.producer.exited(1, generation, 1).unwrap();
            desk.pump().await;
            let notices = desk.app.state::<AgentNotices>();
            let key = NoticeKey::Observed(SessionId::new(1));
            assert!(notices.lock().gate.cooldown(&key).is_some());
            tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(notices.lock().gate.cooldown(&key), None);
        });
    }

    #[test]
    fn mute_and_both_cooldowns_hold_for_either_kind_of_agent() {
        let (mut desk, runtime) = desk("notice-mute-cooldowns");
        let muted = quiet_agent(&desk);
        agent_notice_mute(
            desk.app.state(),
            desk.app.state(),
            AgentKeyView::from(&muted.key),
            Some(true),
        )
        .unwrap();
        let project = ProjectId::parse("shared-project").unwrap();
        runtime.block_on(async {
            // The two terminals share a project even between observed runs.
            let _terminals = [1, 2].map(|session| {
                use tauminus_app::ports::{TerminalStream, Terminator};

                struct Shell;
                impl Terminator for Shell {
                    fn terminate(&self) {}
                }

                let sessions = desk.app.state::<Arc<SessionManager>>();
                let id = SessionId::new(session);
                let (input, receiver) = tokio::sync::mpsc::channel(1);
                let (sender, events) = tokio::sync::mpsc::channel(1);
                sessions.attach_kept(
                    sessions.reserve_as(id).unwrap(),
                    TerminalStream {
                        input,
                        events,
                        terminator: Box::new(Shell),
                    },
                    tauminus_domain::SessionMeta::local(),
                    None,
                );
                sessions.set_project(id, project.clone());
                (sender, receiver)
            });
            desk.say(&muted, 1, StatusState::Blocked(None));
            let (first, one) = desk.find(1);
            let (second, two) = desk.find(2);
            let (third, three) = desk.find(3);
            desk.run_says(1, one, 1, StatusState::Blocked(None));
            assert_eq!(desk.after(1).await, [(desk.run(first), Notice::NeedsInput)]);
            // Within 5 s the project is quiet, and so is the session.
            desk.run_says(2, two, 1, StatusState::Blocked(None));
            desk.run_says(1, one, 2, StatusState::Working);
            desk.pump().await;
            desk.run_says(1, one, 3, StatusState::Blocked(None));
            assert_eq!(desk.after(1).await, []);
            // A run in no known project has only its own cooldown.
            desk.run_says(3, three, 1, StatusState::Blocked(None));
            assert_eq!(desk.after(1).await, [(desk.run(third), Notice::NeedsInput)]);
            tokio::time::sleep(Duration::from_secs(5)).await;
            desk.run_says(2, two, 2, StatusState::Working);
            desk.pump().await;
            desk.run_says(2, two, 3, StatusState::Blocked(None));
            assert_eq!(
                desk.after(1).await,
                [(desk.run(second), Notice::NeedsInput)]
            );
        });
    }

    fn attach_terminal(desk: &Desk, session: u64, project: &str) {
        let id = SessionId::new(session.into());
        let attached = crate::ipc_tests::call(
            &desk.app,
            "session_attach",
            serde_json::json!({
                "id": id.hex(), "project": project,
                "onOutput": "__CHANNEL__:1", "onExit": "__CHANNEL__:2",
            }),
        );
        assert!(attached.is_ok(), "{attached:?}");
    }

    fn local_terminal(sessions: &SessionManager, id: SessionId) -> Terminal {
        kept_terminal(sessions, id, tauminus_domain::SessionMeta::local())
    }

    fn kept_terminal(
        sessions: &SessionManager,
        id: SessionId,
        meta: tauminus_domain::SessionMeta,
    ) -> Terminal {
        use tauminus_app::ports::{TerminalStream, Terminator};

        struct Shell;
        impl Terminator for Shell {
            fn terminate(&self) {}
        }

        let (input, receiver) = tokio::sync::mpsc::channel(1);
        let (sender, events) = tokio::sync::mpsc::channel(1);
        sessions.attach_kept(
            sessions.reserve_as(id).unwrap(),
            TerminalStream {
                input,
                events,
                terminator: Box::new(Shell),
            },
            meta,
            None,
        );
        (sender, receiver)
    }

    /// Each pump runs on the app's runtime so the page can attach between reports.
    fn kept_terminals(desk: &Desk, ids: &[u64]) -> Vec<Terminal> {
        let sessions = Arc::clone(&desk.app.state::<Arc<SessionManager>>());
        ids.iter()
            .map(|&session| {
                let id = SessionId::new(session.into());
                let terminal =
                    tauri::async_runtime::block_on(async { local_terminal(&sessions, id) });
                assert_eq!(sessions.project(id), None, "kept with no project");
                terminal
            })
            .collect()
    }

    #[test]
    fn fresh_questions_before_attach_wait_for_the_kept_project() {
        let (mut desk, runtime) = desk("notice-before-attach");
        let _terminals = kept_terminals(&desk, &[1, 2, 3, 4]);
        let asks = StatusState::Blocked(Some(InputKind::Question));
        let [(first, one), (_, two), (third, three), _] = [1, 2, 3, 4].map(|session| {
            let (id, generation) = desk.find(session);
            desk.run_restores(session, generation, asks, None);
            (id, generation)
        });
        runtime.block_on(async {
            assert_eq!(desk.told(10_000).await, []);
            for (session, generation) in [(1, one), (2, two), (3, three)] {
                desk.run_says(session, generation, 2, StatusState::Working);
                desk.run_says(session, generation, 3, asks);
                assert_eq!(desk.told(200).await, [], "no unlabelled notice");
            }
        });
        attach_terminal(&desk, 1, "home");
        let home = ProjectId::parse("home").unwrap();
        assert_eq!(
            runtime.block_on(desk.told(1)),
            [(desk.run(first), Notice::NeedsInput, Some(home))]
        );
        attach_terminal(&desk, 2, "home");
        attach_terminal(&desk, 3, "other");
        attach_terminal(&desk, 4, "quiet");
        let other = ProjectId::parse("other").unwrap();
        assert_eq!(
            runtime.block_on(desk.told(1)),
            [(desk.run(third), Notice::NeedsInput, Some(other))]
        );
        assert_eq!(
            runtime.block_on(desk.told(10_000)),
            [],
            "cooldown and no replay"
        );
    }

    /// Two kept terminals of one project shown again after a restart share
    /// its cooldown: two fresh Done a second apart, or two questions 200 ms
    /// apart, give one notice naming the project. Another project's gives its
    /// own, and five seconds on the first project is told again (#1182).
    #[test]
    fn kept_terminals_shown_again_keep_their_projects_cooldown() {
        let (mut desk, runtime) = desk("notice-restored-project");
        let home = ProjectId::parse("home").unwrap();
        let other = ProjectId::parse("other").unwrap();
        let _terminals = kept_terminals(&desk, &[1, 2, 3]);
        for (session, project) in [(1, "home"), (2, "home"), (3, "other")] {
            attach_terminal(&desk, session, project);
        }
        runtime.block_on(async {
            let runs = [1, 2, 3].map(|session| {
                let (id, generation) = desk.find(session);
                desk.run_restores(session, generation, StatusState::Done, None);
                (session, id, generation)
            });
            assert_eq!(desk.told(10_000).await, [], "the restore is old news");
            let [(one, first, g1), (two, second, g2), (three, third, g3)] = runs;
            for (session, generation) in [(one, g1), (two, g2), (three, g3)] {
                desk.run_says(session, generation, 2, StatusState::Working);
            }
            assert_eq!(desk.told(1).await, []);
            desk.run_says(one, g1, 3, StatusState::Done);
            assert_eq!(desk.told(1_000).await, []);
            desk.run_says(two, g2, 3, StatusState::Done);
            desk.run_says(three, g3, 3, StatusState::Done);
            assert_eq!(
                desk.told(6_000).await,
                [
                    (desk.run(first), Notice::Completed, Some(home.clone())),
                    (desk.run(third), Notice::Completed, Some(other.clone())),
                ],
                "one Done for each project"
            );

            // Questions 200 ms apart, once the sessions' cooldowns are over.
            let asks = StatusState::Blocked(Some(InputKind::Permission));
            desk.run_says(one, g1, 4, asks);
            assert_eq!(
                desk.told(200).await,
                [(desk.run(first), Notice::NeedsInput, Some(home.clone()))]
            );
            desk.run_says(two, g2, 4, asks);
            assert_eq!(desk.told(4_799).await, [], "the project is quiet");
            // Five seconds after the notice the project is told again.
            desk.run_says(two, g2, 5, StatusState::Working);
            assert_eq!(desk.told(2).await, []);
            desk.run_says(two, g2, 6, asks);
            assert_eq!(
                desk.told(1).await,
                [(desk.run(second), Notice::NeedsInput, Some(home))]
            );
        });
    }

    /// What the restore of a terminal from before this run of the app shows
    /// is old news: an open question, a Failed and a Done show, the results
    /// not opened yet, and nobody is told. A change after it is told.
    #[test]
    fn what_the_restore_of_a_terminal_shows_is_told_to_nobody() {
        let (mut desk, runtime) = desk("notice-restored");
        let asks = StatusState::Blocked(Some(InputKind::Permission));
        let agents: Vec<Opened> = (0..3).map(|_| quiet_agent(&desk)).collect();
        runtime.block_on(async {
            let ends = [asks, StatusState::Error, StatusState::Done];
            let mut runs = Vec::new();
            for (n, (agent, end)) in agents.iter().zip(ends).enumerate() {
                desk.restore(agent, 1, end);
                let session = u64::try_from(n).unwrap() + 1;
                let (id, generation) = desk.find(session);
                desk.run_restores(session, generation, end, None);
                runs.push((session, id, generation));
            }
            // A question asked in the batch right after the restore is news.
            let (later, generation) = desk.find(4);
            desk.run_restores(4, generation, StatusState::Done, Some(asks));
            assert_eq!(
                desk.after(10_000).await,
                [(desk.run(later), Notice::NeedsInput)]
            );
            let sessions = &desk.app.state::<AgentsState>().sessions;
            for (agent, (_, id, _)) in agents.iter().zip(&runs).skip(1) {
                assert!(sessions.row(&agent.key).unwrap().unseen, "not opened yet");
                assert!(observed_run(desk.app.handle(), *id).unwrap().unseen());
            }
            let done = sessions.row(&agents[2].key).unwrap();
            assert_eq!(done.state.result(), Some(TurnResult::Completed), "Done");

            // What happens after the restore is told.
            desk.say(&agents[2], 2, asks);
            let (session, id, generation) = runs[2];
            desk.run_says(session, generation, 3, asks);
            let mut told = desk.after(1).await;
            told.sort_by_key(|(target, _)| matches!(target, NoticeTarget::Observed(_)));
            assert_eq!(
                told,
                [
                    (agent_target(&agents[2]), Notice::NeedsInput),
                    (desk.run(id), Notice::NeedsInput)
                ]
            );
            desk.say(&agents[0], 2, StatusState::Working);
            desk.say(&agents[0], 3, StatusState::Done);
            assert_eq!(
                desk.after(1_501).await,
                [(agent_target(&agents[0]), Notice::Completed)]
            );
        });
    }

    /// A kept terminal that comes back after the watchers' first snapshot,
    /// still at the permission prompt it had, is back in the list waiting and
    /// counted, and nobody is told. Working and a new prompt are told once
    /// (#1182, spec A17).
    #[test]
    fn a_terminal_back_after_the_snapshot_is_told_only_its_new_prompt() {
        let (mut desk, runtime) = desk("notice-restored-prompt");
        let asks = StatusState::Blocked(Some(InputKind::Permission));
        let agent = quiet_agent(&desk);
        runtime.block_on(async {
            // The watchers start before the terminal is back.
            let hub = desk.app.state::<ObservedAgents>().observations();
            assert_eq!(hub.snapshot().rows, [] as [ObservedRun; 0]);
            desk.observed.reload(desk.app.handle(), &hub);
            assert_eq!(desk.after(1).await, []);

            desk.restore(&agent, 1, asks);
            let (id, generation) = desk.find(1);
            desk.run_restores(1, generation, asks, None);
            assert_eq!(desk.after(10_000).await, [], "the old prompt is old news");
            let row = desk.app.state::<AgentsState>().sessions.row(&agent.key);
            let row = row.unwrap();
            assert!(row.state.activity().needs_input(), "waiting, so counted");
            assert_eq!(row.state.input_kind(), Some(InputKind::Permission));
            let run = observed_run(desk.app.handle(), id).unwrap();
            assert!(run.status.activity.needs_input(), "waiting, so counted");
            assert_eq!(run.status.input_kind, Some(InputKind::Permission));

            desk.say(&agent, 2, StatusState::Working);
            desk.run_says(1, generation, 2, StatusState::Working);
            assert_eq!(desk.after(1).await, []);
            desk.say(&agent, 3, asks);
            desk.run_says(1, generation, 3, asks);
            let mut told = desk.after(1).await;
            told.sort_by_key(|(target, _)| matches!(target, NoticeTarget::Observed(_)));
            assert_eq!(
                told,
                [
                    (agent_target(&agent), Notice::NeedsInput),
                    (desk.run(id), Notice::NeedsInput)
                ]
            );
            assert_eq!(desk.after(10_000).await, [], "once");
        });
    }

    /// An agent whose process fails on its own while it works in the
    /// background is told Failed once, at once, though its row goes right
    /// after; an exit with 0, one the user asked for or a lost connection
    /// tells nothing. Through the session's own end, not a report. A click on
    /// the notice after the removal focuses nothing.
    #[test]
    fn an_agent_that_exits_with_a_failure_is_told_failed_once() {
        let (mut desk, runtime) = desk("notice-exit-failed");
        let agents: Vec<Opened> = (0..5).map(|_| quiet_agent(&desk)).collect();
        let sessions = Arc::clone(&desk.app.state::<AgentsState>().sessions);
        let manager = Arc::clone(&desk.app.state::<Arc<SessionManager>>());
        // The session ends on the app's runtime, in real time; this one's clock
        // is paused, so the test thread waits for it.
        let gone = |agent: &Opened| {
            let start = std::time::Instant::now();
            while sessions.is_agent(&agent.key) {
                assert!(start.elapsed() < Duration::from_secs(10), "the row stays");
                std::thread::park_timeout(Duration::from_millis(5));
            }
        };
        runtime.block_on(async {
            for agent in &agents {
                desk.say(agent, 1, StatusState::Working);
            }
            assert_eq!(desk.after(1).await, []);
            let end = |agent: &Opened, event| agent.output.try_send(event).unwrap();
            end(
                &agents[0],
                TerminalEvent::Exited {
                    code: Some(1),
                    signal: None,
                },
            );
            gone(&agents[0]);
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&agents[0]), Notice::Failed)]
            );
            end(
                &agents[4],
                TerminalEvent::Exited {
                    code: Some(7),
                    signal: None,
                },
            );
            gone(&agents[4]);
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&agents[4]), Notice::Failed)],
                "any status but 0"
            );
            end(
                &agents[1],
                TerminalEvent::Exited {
                    code: Some(0),
                    signal: None,
                },
            );
            gone(&agents[1]);
            manager.close(agents[2].session).unwrap();
            end(
                &agents[2],
                TerminalEvent::Exited {
                    code: Some(1),
                    signal: None,
                },
            );
            gone(&agents[2]);
            end(&agents[3], TerminalEvent::Lost);
            let start = std::time::Instant::now();
            while sessions
                .row(&agents[3].key)
                .is_some_and(|row| row.attached.is_some())
            {
                assert!(start.elapsed() < Duration::from_secs(10), "still attached");
                std::thread::park_timeout(Duration::from_millis(5));
            }
            assert_eq!(
                desk.after(10_000).await,
                [],
                "one notice each, and only for exit 1 and 7"
            );
        });
        // A click on the notice after the removal finds no agent to focus; one
        // on the agent whose connection was lost still finds it.
        let state = desk.app.state::<crate::lifecycle::LifecycleState>();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        state.set_channel(tauri::ipc::Channel::new(move |body| {
            if let tauri::ipc::InvokeResponseBody::Json(json) = body
                && let Ok(event) = serde_json::from_str::<crate::lifecycle::LifecycleEvent>(&json)
            {
                sink.lock().unwrap().push(event);
            }
            Ok(())
        }));
        let click = |agent: &Opened| {
            activate_session(desk.app.handle(), AgentKeyView::from(&agent.key));
            std::mem::take(&mut *seen.lock().unwrap())
        };
        assert_eq!(click(&agents[0]), [], "exit 1, removed");
        assert_eq!(click(&agents[4]), [], "exit 7, removed");
        assert_eq!(
            click(&agents[3]),
            [crate::lifecycle::LifecycleEvent::AgentNoticeOpened {
                key: AgentKeyView::from(&agents[3].key),
                click: 1,
            }]
        );
    }

    /// An agent killed by a signal nobody sent through the app is told Failed
    /// once, at once, when it was working; one that was doing nothing, or
    /// whose Done was seen, is told nothing, killed or exited with 1. Nor is
    /// one the user closed. Through the session's own end, as the holder
    /// says it.
    #[test]
    fn an_agent_killed_by_a_signal_is_told_failed_only_when_it_worked() {
        let (mut desk, runtime) = desk("notice-exit-signal");
        let agents: Vec<Opened> = (0..6).map(|_| quiet_agent(&desk)).collect();
        let sessions = Arc::clone(&desk.app.state::<AgentsState>().sessions);
        let manager = Arc::clone(&desk.app.state::<Arc<SessionManager>>());
        let gone = |agent: &Opened| {
            let start = std::time::Instant::now();
            while sessions.is_agent(&agent.key) {
                assert!(start.elapsed() < Duration::from_secs(10), "the row stays");
                std::thread::park_timeout(Duration::from_millis(5));
            }
        };
        let killed = TerminalEvent::Exited {
            code: None,
            signal: Some(9),
        };
        let failed = TerminalEvent::Exited {
            code: Some(1),
            signal: None,
        };
        runtime.block_on(async {
            let end = |agent: &Opened, event: &TerminalEvent| {
                agent.output.try_send(event.clone()).unwrap();
                gone(agent);
            };
            desk.say(&agents[0], 1, StatusState::Working);
            assert_eq!(desk.after(1).await, []);
            end(&agents[0], &killed);
            assert_eq!(
                desk.after(1).await,
                [(agent_target(&agents[0]), Notice::Failed)]
            );

            // Doing nothing: no turn ran.
            desk.say(&agents[1], 1, StatusState::Idle);
            desk.say(&agents[2], 1, StatusState::Idle);
            // Done, and seen.
            for agent in &agents[3..5] {
                desk.say(agent, 1, StatusState::Working);
                desk.pump().await;
                desk.say(agent, 2, StatusState::Done);
            }
            let mut done = desk.after(1_501).await;
            done.sort_by_key(|(target, _)| format!("{target:?}"));
            let mut told = [&agents[3], &agents[4]].map(|a| (agent_target(a), Notice::Completed));
            told.sort_by_key(|(target, _)| format!("{target:?}"));
            assert_eq!(done, told);
            for agent in &agents[3..5] {
                crate::agents::agent_seen(
                    desk.app.state(),
                    desk.app.state(),
                    AgentKeyView::from(&agent.key),
                    None,
                    Some("1".into()),
                )
                .unwrap();
            }
            // Closed by the user: the app's own signal ends it.
            desk.say(&agents[5], 1, StatusState::Working);
            assert_eq!(desk.after(10_000).await, []);
            end(&agents[1], &killed);
            end(&agents[2], &failed);
            end(&agents[3], &killed);
            end(&agents[4], &failed);
            manager.close(agents[5].session).unwrap();
            end(&agents[5], &killed);
            assert_eq!(desk.after(10_000).await, [], "only the working one");
        });
    }

    /// A run first read with a result, in a terminal of this run of the app,
    /// is told once. Runs read after lost changes are not.
    #[test]
    fn a_result_a_run_is_found_with_is_told_once() {
        let (mut desk, runtime) = desk("notice-found-result");
        let agent = quiet_agent(&desk);
        runtime.block_on(async {
            // Neither watcher saw the turn run: its end is all it hears.
            desk.say(&agent, 1, StatusState::Done);
            // The observer binds a run and applies what its CLI said before
            // in one batch: the run is first read with its result.
            desk.local(1);
            let generation = desk.producer.attach(1);
            let done = StatusReport {
                state: StatusState::Done,
                question: None,
                app: Some("codex".to_owned()),
                id: None,
            };
            let stamp = Stamp {
                seq: 1,
                at: HostTime(1),
            };
            let id = desk.producer.hub.batch(|b| {
                let session = SessionId::new(1);
                let id = b
                    .report(session, generation, identity(1), status("codex"))
                    .unwrap();
                b.status_report(session, generation, identity(1), &done, stamp)
                    .unwrap();
                id
            });
            let told = desk.after(2_000).await;
            assert_eq!(told.len(), 2, "{told:?}");
            assert!(told.contains(&(agent_target(&agent), Notice::Completed)));
            assert!(told.contains(&(desk.run(id), Notice::Completed)));
            desk.say(&agent, 2, StatusState::Done);
            desk.run_says(1, generation, 2, StatusState::Done);
            assert_eq!(desk.after(10_000).await, []);

            // Changes are lost, and the stream goes on with older ones the
            // new snapshot already has.
            let hub = desk.app.state::<ObservedAgents>().observations();
            let mut lagged = hub.subscribe();
            desk.run_says(1, generation, 3, StatusState::Working);
            desk.run_says(1, generation, 4, StatusState::Done);
            let replayed: Vec<_> = std::iter::from_fn(|| lagged.try_next()).collect();
            assert_eq!(replayed.len(), 2);
            while desk.stream.try_next().is_some() {}
            for item in std::iter::once(StreamItem::Gap).chain(replayed) {
                let show = desk.show();
                desk.observed.observe(desk.app.handle(), &hub, item, show);
            }
            assert_eq!(desk.after(10_000).await, []);
        });
    }

    #[test]
    fn a_pane_followed_by_its_reports_keeps_its_cooldown_across_runs() {
        let (mut desk, runtime) = desk("notice-followed");
        runtime.block_on(async {
            desk.local(1);
            let session = SessionId::new(1);
            let binding = PaneBinding {
                host: HostRef::Local,
                instance: ConnectionInstance::LOCAL,
                session,
                pane: None,
            };
            let mut generation = desk.producer.hub.claim_reports(binding, false).unwrap();
            let mut told = Vec::new();
            // Each program takes the place of the one before and asks.
            for (seq, app) in [(1, "claude-code"), (2, "codex"), (3, "claude-code")] {
                let report = StatusReport {
                    state: StatusState::Blocked(None),
                    question: None,
                    app: Some(app.to_owned()),
                    id: None,
                };
                let stamp = Stamp {
                    seq,
                    at: HostTime(seq),
                };
                generation = desk.producer.hub.batch(|b| {
                    b.followed_report(session, generation, &report, stamp, false)
                        .unwrap()
                });
                told.extend(desk.after(100).await);
            }
            assert_eq!(told.len(), 1, "{told:?}");
        });
    }

    fn ssh_terminals(
        app: &tauri::App<tauri::test::MockRuntime>,
        hosts: [(u128, &HostId); 2],
    ) -> impl Sized + use<> {
        use tauminus_app::ports::{TerminalStream, Terminator};
        use tauminus_domain::{SessionKind, SessionMeta};

        struct Shell;
        impl Terminator for Shell {
            fn terminate(&self) {}
        }

        let sessions = app.state::<Arc<SessionManager>>();
        hosts.map(|(raw, host)| {
            let id = SessionId::new(raw);
            let (input, receiver) = tokio::sync::mpsc::channel(1);
            let (sender, events) = tokio::sync::mpsc::channel(1);
            sessions.attach_kept(
                sessions.reserve_as(id).unwrap(),
                TerminalStream {
                    input,
                    events,
                    terminator: Box::new(Shell),
                },
                SessionMeta {
                    opened_from: Some(host.clone()),
                    ..SessionMeta::of(SessionKind::Ssh)
                },
                None,
            );
            (sender, receiver)
        })
    }

    #[test]
    fn two_ssh_panes_wait_for_one_labelled_project_notice() {
        use tauminus_domain::{Endpoint, HostName, SavedHost, SessionKind, SessionMeta, UserName};

        let (mut desk, runtime) = seeded_desk("notice-ssh-project", |dir| {
            std::fs::create_dir_all(dir).unwrap();
            let projects = serde_json::json!({"version": 1, "projects": [{
                "id": "api", "host": "web", "path": "/srv/api", "name": "API",
                "origin": {"kind": "manual"}, "order": 0
            }]});
            std::fs::write(dir.join("projects.json"), projects.to_string()).unwrap();
        });
        let sessions = Arc::clone(&desk.app.state::<Arc<SessionManager>>());
        let host = SavedHost {
            id: HostId::parse("web").unwrap(),
            identity: None,
            login: Endpoint::new(
                UserName::parse("ops").unwrap(),
                HostName::parse("web.test").unwrap(),
                22,
            )
            .unwrap(),
        };
        runtime.block_on(async {
            let _terminals = [1, 2].map(|raw| {
                let meta = SessionMeta {
                    host: Some(host.clone()),
                    ..SessionMeta::of(SessionKind::Ssh)
                };
                kept_terminal(&sessions, SessionId::new(raw), meta)
            });
            let project = ProjectId::parse("api").unwrap();
            for raw in [1, 2] {
                let (id, generation) = desk.find(raw);
                desk.run_says(raw, generation, 1, StatusState::Blocked(None));
                assert_eq!(desk.told(225).await, []);
                sessions.set_project(SessionId::new(raw.into()), project.clone());
                let told =
                    (raw == 1).then(|| (desk.run(id), Notice::NeedsInput, Some(project.clone())));
                assert_eq!(desk.told(1).await, Vec::from_iter(told));
            }
            assert_eq!(desk.bodies(), ["Codex \u{b7} web / API"]);
        });
    }

    #[test]
    fn closing_a_muted_ssh_pane_during_done_never_uses_local_settings() {
        let (mut desk, runtime) = desk("notice-closing-ssh");
        let host = HostId::parse("muted").unwrap();
        write_in(
            &desk.app,
            &Scope::Host(host.clone()),
            "notify.completed",
            false,
        );
        runtime.block_on(async {
            let _terminals = ssh_terminals(&desk.app, [(1, &host), (2, &host)]);
            let hub = Arc::clone(&desk.producer.hub);
            for raw in [1, 2] {
                let session = SessionId::new(raw);
                let binding = PaneBinding {
                    host: HostRef::Saved(host.clone()),
                    instance: ConnectionInstance::LOCAL,
                    session,
                    pane: None,
                };
                let generation = hub.claim_reports(binding, false).unwrap();
                let report = StatusReport {
                    state: StatusState::Done,
                    app: Some("codex".to_owned()),
                    question: None,
                    id: None,
                };
                let stamp = Stamp {
                    seq: 1,
                    at: HostTime(1),
                };
                hub.batch(|b| b.followed_report(session, generation, &report, stamp, false))
                    .unwrap();
            }
            let (local, generation) = desk.find(3);
            desk.run_says(3, generation, 1, StatusState::Done);
            assert_eq!(desk.after(1_400).await, []);
            let closing = SessionId::new(1);
            desk.app
                .state::<Arc<SessionManager>>()
                .close(closing)
                .unwrap();
            assert_eq!(
                desk.after(101).await,
                [(desk.run(local), Notice::Completed)]
            );
            assert!(hub.snapshot().rows.iter().any(|row| row.session == closing));
            assert_eq!(desk.after(5_000).await, []);
        });
    }

    #[test]
    fn a_followed_agent_on_a_saved_host_uses_that_hosts_name_and_settings() {
        use tauminus_domain::{Host, HostName, Label};

        let (mut desk, runtime) = desk("notice-followed-saved-host");
        let prod = HostId::parse("prod").unwrap();
        let staging = HostId::parse("staging").unwrap();
        tauri::async_runtime::block_on(desk.app.state::<Hosts>().book().unwrap().edit(
            |inventory| {
                inventory.put_host(Host::new(
                    prod.clone(),
                    Label::parse("Production").unwrap(),
                    HostName::parse("prod.example").unwrap(),
                ))?;
                inventory.put_host(Host::new(
                    staging.clone(),
                    Label::parse("Staging").unwrap(),
                    HostName::parse("staging.example").unwrap(),
                ))
            },
        ))
        .unwrap();
        write_in(
            &desk.app,
            &Scope::Host(staging.clone()),
            "notify.input",
            false,
        );
        write_in(
            &desk.app,
            &Scope::Host(prod.clone()),
            "notify.completed",
            false,
        );

        let hub = Arc::clone(&desk.producer.hub);
        runtime.block_on(async {
            let _terminals = ssh_terminals(&desk.app, [(1, &prod), (2, &staging)]);
            let claim = |raw: u128, host: &HostId| {
                let binding = PaneBinding {
                    host: HostRef::Saved(host.clone()),
                    instance: ConnectionInstance::LOCAL,
                    session: SessionId::new(raw),
                    pane: None,
                };
                hub.claim_reports(binding, false).unwrap()
            };
            let mut prod_gen = claim(1, &prod);
            let mut staging_gen = claim(2, &staging);
            let report = |session: u128,
                          generation: RunGeneration,
                          seq: u64,
                          state: StatusState| {
                let report = StatusReport {
                    state,
                    question: None,
                    app: Some("codex".to_owned()),
                    id: None,
                };
                let stamp = Stamp {
                    seq,
                    at: HostTime(seq),
                };
                hub.batch(|b| {
                    b.followed_report(SessionId::new(session), generation, &report, stamp, false)
                        .unwrap()
                })
            };
            let target = |raw: u128| {
                let row = hub
                    .snapshot()
                    .rows
                    .into_iter()
                    .find(|row| row.session == SessionId::new(raw))
                    .unwrap();
                NoticeTarget::Observed(ObservedRunView::from(&row))
            };

            // Staging has notify.input off; Production still notifies and names itself.
            prod_gen = report(1, prod_gen, 1, StatusState::Blocked(None));
            staging_gen = report(2, staging_gen, 1, StatusState::Blocked(None));
            assert_eq!(desk.after(10).await, [(target(1), Notice::NeedsInput)]);
            assert_eq!(desk.bodies(), ["Codex \u{b7} Production / Unassigned"]);

            // Past the cooldown, Production has notify.completed off; Staging still notifies.
            tokio::time::sleep(Duration::from_secs(6)).await;
            prod_gen = report(1, prod_gen, 2, StatusState::Working);
            staging_gen = report(2, staging_gen, 2, StatusState::Working);
            desk.pump().await;
            report(1, prod_gen, 3, StatusState::Done);
            report(2, staging_gen, 3, StatusState::Done);
            assert_eq!(desk.after(2_000).await, [(target(2), Notice::Completed)]);
            assert_eq!(desk.bodies(), ["Codex \u{b7} Staging / Unassigned"]);
        });
    }

    #[test]
    fn the_latest_observed_click_waits_for_the_page_once() {
        use crate::lifecycle::{LifecycleEvent, LifecycleState};
        let (desk, _runtime) = desk("notice-before-page");
        let _terminals = kept_terminals(&desk, &[1, 2]);
        let state = desk.app.state::<LifecycleState>();
        state.page_reloaded();
        let mut clicks = Vec::new();
        for session in [1, 2] {
            let (id, _) = desk.find(session);
            let run = ObservedRunView::from(&observed_run(desk.app.handle(), id).unwrap());
            open_run(&desk, run.clone());
            clicks.push(LifecycleEvent::ObservedNoticeOpened {
                observation_id: run.observation_id,
                generation: run.generation,
            });
        }
        let seen = Arc::new(Mutex::new(Vec::new()));
        for _ in 0..2 {
            let sink = Arc::clone(&seen);
            state.set_channel(tauri::ipc::Channel::new(move |body| {
                if let tauri::ipc::InvokeResponseBody::Json(json) = body {
                    let event = serde_json::from_str::<LifecycleEvent>(&json).unwrap();
                    sink.lock().unwrap().push(event);
                }
                Ok(())
            }));
        }
        assert_eq!(*seen.lock().unwrap(), clicks[1..]);
    }

    #[test]
    fn native_click_arguments_keep_the_observation_and_generation() {
        let run = ObservedRunView {
            observation_id: "42".into(),
            generation: 7,
        };
        let target = NoticeTarget::Observed(run.clone());
        let notices = AgentNotices::default();
        let payload = serde_json::to_string(&notices.click(&target)).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&payload).unwrap(),
            serde_json::json!({"observationId": "42", "generation": 7, "launch": notices.launch})
        );
        assert_eq!(
            serde_json::from_str::<Clicked>(&payload).unwrap(),
            Clicked::Observed(ObservedClick {
                launch: notices.launch,
                run,
            })
        );
        let agent = AgentKeyView {
            host_id: None,
            instance: "plain:0123456789abcdef0123456789abcdef".into(),
            runtime_id: "pty".into(),
        };
        let old = serde_json::to_string(&agent).unwrap();
        assert_eq!(
            serde_json::from_str::<Clicked>(&old).unwrap(),
            Clicked::Agent(agent)
        );
    }

    #[test]
    fn an_observed_notice_opens_only_in_the_launch_that_showed_it() {
        use crate::lifecycle::LifecycleState;

        let earlier = FakeProducer::new();
        earlier
            .found(1, earlier.attach(1), "claude-code", 7)
            .unwrap();
        let run = ObservedRunView::from(&earlier.hub.snapshot().rows[0]);
        assert_eq!(run.observation_id, "o1");
        assert_eq!(run.generation, 1);
        let target = NoticeTarget::Observed(run.clone());
        let old = AgentNotices::default().click(&target);

        let (desk, runtime) = desk("notice-launch");
        let _entered = runtime.enter();
        let (id, _) = desk.find(1);
        assert_eq!(desk.run(id), target);
        let state = desk.app.state::<LifecycleState>();
        state.set_in_tray(true);
        let tap = |payload: serde_json::Value, expected: Option<Clicked>| {
            let event = serde_json::from_value(serde_json::json!({
                "actionId": "tap",
                "notification": { "id": 7, "extra": { "observedRun": payload } },
            }))
            .unwrap();
            let clicked = opened(&event);
            assert_eq!(clicked, expected);
            assert_eq!(serde_json::from_value::<Clicked>(payload).ok(), expected);
            if let Some(clicked) = clicked {
                activate_click(desk.app.handle(), clicked);
            }
        };
        tap(serde_json::json!(old), Some(old));
        assert!(state.in_tray());
        tap(serde_json::json!(run), None);
        assert!(state.in_tray());
        let current = desk.app.state::<AgentNotices>().click(&target);
        tap(serde_json::json!(current), Some(current));
        assert!(!state.in_tray());
    }

    #[test]
    fn a_click_on_a_notice_of_a_run_that_ended_or_was_replaced_focuses_nothing() {
        use crate::lifecycle::{LifecycleEvent, LifecycleState};
        let producer = FakeProducer::new();
        let builder = tauri::test::mock_builder().manage(ObservedAgents::new(producer.hub.clone()));
        let (app, _scratch) = crate::ipc_tests::app_with_builder("notice-click", |_| {}, builder);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        app.state::<LifecycleState>()
            .set_channel(tauri::ipc::Channel::new(move |body| {
                if let tauri::ipc::InvokeResponseBody::Json(json) = body
                    && let Ok(event) = serde_json::from_str::<LifecycleEvent>(&json)
                {
                    sink.lock().unwrap().push(event);
                }
                Ok(())
            }));
        let click = |run: &ObservedRunView| {
            let target = app
                .state::<AgentNotices>()
                .click(&NoticeTarget::Observed(run.clone()));
            let event = serde_json::from_value(serde_json::json!({
                "actionId": "tap",
                "notification": { "id": 7, "extra": { "observedRun": target } },
            }))
            .unwrap();
            activate_click(
                app.handle(),
                opened(&event).expect("an observed run's notice"),
            );
            std::mem::take(&mut *seen.lock().unwrap())
        };
        let generation = producer.attach(1);
        let id = producer.found(1, generation, "codex", 7).unwrap();
        let run = ObservedRunView::from(&observed_run(app.handle(), id).unwrap());
        let state = app.state::<LifecycleState>();
        state.set_in_tray(true);
        assert_eq!(
            click(&run),
            [
                LifecycleEvent::RestoredFromTray,
                LifecycleEvent::ObservedNoticeOpened {
                    observation_id: run.observation_id.clone(),
                    generation: run.generation,
                }
            ]
        );
        assert!(!state.in_tray());
        state.set_in_tray(true);
        let next = producer.exited(1, generation, 7).unwrap();
        assert_eq!(click(&run), [], "the run ended");
        assert!(state.in_tray());
        producer.found(1, next, "codex", 8).unwrap();
        assert_eq!(click(&run), [], "the pane holds another run");
        assert!(state.in_tray());
    }
}

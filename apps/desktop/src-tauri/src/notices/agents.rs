// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Agent notifications are derived exclusively from the backend's live list.
use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::Instant;

use tauminus_app::agents::{AgentChange, AgentRow, ListEvent};
use tauminus_domain::agent_status::{Activity, TurnResult};
use tauminus_domain::notify_gate::{Notice, NotifyGate};
use tauminus_domain::settings::Value;
use tauminus_domain::{HostRef, SessionKey};
use tauri::{AppHandle, Manager, Runtime, State};

use crate::agents::{AgentKeyView, AgentsState};
use crate::hosts::Hosts;
use crate::ipc::CommandError;
use crate::projects::ProjectsState;
use crate::settings::Settings;

pub(crate) struct AgentNotices {
    started: Instant,
    state: Mutex<Device>,
}

#[derive(Default)]
struct Device {
    gate: NotifyGate,
    pane: Option<SessionKey>,
    focused: bool,
}

impl Default for AgentNotices {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            state: Mutex::default(),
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
        self.lock().gate.cancel(key);
    }
    pub(crate) fn seen(&self, key: &SessionKey) {
        self.lock().gate.seen(key);
    }
}

/// The live agent pane currently selected on this device, if any.
#[tauri::command]
#[specta::specta]
pub(crate) fn agent_notice_pane(
    notices: State<'_, AgentNotices>,
    key: Option<AgentKeyView>,
) -> Result<(), CommandError> {
    let key = key.map(SessionKey::try_from).transpose()?;
    let mut s = notices.lock();
    s.pane = key.clone();
    let focused = s.focused;
    s.gate.shown(key.filter(|_| focused));
    Ok(())
}

/// Read this session's mute state, optionally changing it on this device.
#[tauri::command]
#[specta::specta]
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
    let mut state = notices.lock();
    if let Some(muted) = muted {
        state.gate.mute(&key, muted);
    }
    Ok(state.gate.is_muted(&key))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Observation {
    activity: Activity,
    serial: u64,
    input: Option<tauminus_domain::agent_status::InputKind>,
    asked: Option<tauminus_domain::agent_status::HostTime>,
    stale: bool,
}

impl From<&AgentRow> for Observation {
    fn from(row: &AgentRow) -> Self {
        Self {
            activity: row.state.activity(),
            serial: row.state.result_serial(),
            input: row.state.input_kind(),
            asked: row.question.as_ref().map(|(at, _)| *at),
            stale: row.state.is_stale(),
        }
    }
}

pub(crate) fn watch<R: Runtime>(app: AppHandle<R>) {
    let mut list = app.state::<AgentsState>().sessions.subscribe();
    tauri::async_runtime::spawn(async move {
        let mut watcher = Watcher::default();
        while let Some(event) = list.next().await {
            watcher.observe(&app, event, show_native);
        }
    });
}

#[derive(Default)]
struct Watcher {
    known: HashMap<SessionKey, Observation>,
    timers: HashMap<SessionKey, tauri::async_runtime::JoinHandle<()>>,
}

impl Watcher {
    fn observe<R: Runtime>(
        &mut self,
        app: &AppHandle<R>,
        event: ListEvent,
        show: impl FnOnce(AppHandle<R>, AgentKeyView, String, String, bool) + Send + 'static,
    ) {
        let notices = app.state::<AgentNotices>();
        match event {
            ListEvent::Rows(rows) => {
                for (_, timer) in self.timers.drain() {
                    timer.abort();
                }
                let snapshot: HashMap<_, _> = rows
                    .iter()
                    .map(|r| (r.key.clone(), Observation::from(r)))
                    .collect();
                let mut device = notices.lock();
                for key in self.known.keys() {
                    if snapshot.contains_key(key) {
                        device.gate.seen(key);
                    } else {
                        device.gate.remove(key);
                    }
                }
                self.known = snapshot;
            }
            ListEvent::Change(AgentChange::Removed(key)) => {
                self.known.remove(&key);
                if let Some(t) = self.timers.remove(&key) {
                    t.abort();
                }
                notices.lock().gate.remove(&key);
            }
            ListEvent::Change(AgentChange::Row(row)) => {
                let current = Observation::from(row.as_ref());
                let last = self.known.insert(row.key.clone(), current);
                let input = current.activity == Activity::NeedsInput
                    && last.is_none_or(|l| {
                        l.activity != Activity::NeedsInput
                            || l.input != current.input
                            || l.asked != current.asked
                    });
                let finished = last.map_or(current.serial != 0, |l| l.serial != current.serial);
                let kind = if input {
                    Some(Notice::NeedsInput)
                } else if finished && current.activity != Activity::Working {
                    match row.state.result() {
                        Some(TurnResult::Failed) if row.unseen => Some(Notice::Failed),
                        Some(TurnResult::Completed) if row.unseen => Some(Notice::Completed),
                        Some(TurnResult::Interrupted) => Some(Notice::Interrupted),
                        _ => None,
                    }
                } else {
                    None
                };
                let mut s = notices.lock();
                if current.stale || (finished && kind.is_none()) {
                    s.gate.seen(&row.key);
                    return;
                }
                if current.activity == Activity::Working
                    && last.is_none_or(|l| l.activity != Activity::Working)
                {
                    s.gate.working(&row.key);
                }
                let Some(kind) = kind else {
                    return;
                };
                let now = notices.started.elapsed();
                let Some(due) = s.gate.report(now, &row.key, kind) else {
                    return;
                };
                if let Some(t) = self.timers.remove(&row.key) {
                    t.abort();
                }
                let handle = app.clone();
                let key = row.key.clone();
                let project = row.project.clone();
                self.timers.insert(
                    row.key.clone(),
                    tauri::async_runtime::spawn(async move {
                        tokio::time::sleep(due.saturating_sub(now)).await;
                        deliver(handle, key, project, current, show).await;
                    }),
                );
            }
        }
    }
}

fn agent_body(host: &str, project: &str) -> String {
    super::notice_text(
        &format!("{host} / {project}"),
        120,
        cfg!(target_os = "linux"),
    )
}

fn enabled(
    book: &tauminus_app::settings::SettingsBook,
    id: &str,
    host: Option<&tauminus_domain::HostId>,
) -> bool {
    matches!(book.get(id, host), Ok((Value::Bool(true), _)))
}

async fn deliver<R: Runtime>(
    app: AppHandle<R>,
    key: SessionKey,
    project_id: Option<tauminus_domain::ProjectId>,
    witness: Observation,
    show: impl FnOnce(AppHandle<R>, AgentKeyView, String, String, bool) + Send + 'static,
) {
    let saved_host = match &key.host {
        HostRef::Saved(id) => Some(id),
        HostRef::Local => None,
    };
    let host = if let Some(id) = saved_host {
        let hosts = app.state::<Hosts>();
        let Ok(book) = hosts.book() else {
            return;
        };
        book.snapshot()
            .await
            .host(id)
            .map(|h| h.label.as_str().to_owned())
            .unwrap_or_else(|| id.as_str().to_owned())
    } else {
        "This computer".to_owned()
    };
    let project = project_id
        .as_ref()
        .and_then(|id| app.state::<ProjectsState>().projects().ok()?.find(id).ok())
        .map(|p| p.name.as_str().to_owned())
        .unwrap_or_else(|| "Unassigned".to_owned());
    // Only saved labels cross into the OS. The row's question, terminal bytes
    // and any tool arguments are never part of the notification.
    let body = agent_body(&host, &project);
    if let Err(error) = tauri::async_runtime::spawn_blocking(move || {
        let Some(row) = app.state::<AgentsState>().sessions.row(&key) else {
            return;
        };
        if row.project != project_id || Observation::from(&row) != witness {
            return;
        }
        let saved_host = match &key.host {
            HostRef::Saved(id) => Some(id),
            HostRef::Local => None,
        };
        let settings = app.state::<Settings>();
        let Ok(book) = settings.book() else {
            return;
        };
        let notices = app.state::<AgentNotices>();
        let kind = notices.lock().gate.take(
            notices.started.elapsed(),
            &key,
            project_id.as_ref(),
            |kind| {
                (!matches!(kind, Notice::Completed | Notice::Failed) || row.unseen)
                    && tauminus_app::notify::permitted(book, kind.setting(), saved_host)
            },
        );
        let Some(kind) = kind else {
            return;
        };
        let sound = enabled(book, "notify.sound", None);
        let key = AgentKeyView::from(&key);
        let title = format!("Tauminus - {}", kind.label());
        show(app, key, title, body, sound);
    })
    .await
    {
        tracing::warn!(%error, "agent notification delivery task failed");
    }
}

fn show_native<R: Runtime>(
    app: AppHandle<R>,
    key: AgentKeyView,
    title: String,
    body: String,
    sound: bool,
) {
    let mut notification = super::activity::native(&app, &title, &body, sound);
    notification.action("default", "Open session");
    match notification.show() {
        Ok(handle) => {
            let activate = move || {
                activate_session(&app, key);
            };
            #[cfg(target_os = "windows")]
            {
                use notify_rust::NotificationResponse;
                let _ = handle.wait_for_response(move |response: &NotificationResponse| {
                    if response.is_default_action()
                        || matches!(response, NotificationResponse::Action(key) if key == "default")
                    {
                        activate();
                    }
                });
            }
            #[cfg(not(target_os = "windows"))]
            handle.wait_for_action(move |action| {
                if action == "default" {
                    activate();
                }
            });
        }
        Err(error) => tracing::warn!(%error,"could not show agent notification"),
    }
}

pub(crate) fn activate_session<R: Runtime>(app: &AppHandle<R>, key: AgentKeyView) {
    let handle = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        crate::lifecycle::restore_main_window(&handle);
        handle
            .state::<crate::lifecycle::LifecycleState>()
            .send(crate::lifecycle::LifecycleEvent::AgentNoticeOpened { key });
    }) {
        tracing::warn!(%error, "could not activate the agent notification on the main thread");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn quiet_mode_keeps_the_needs_input_mark_and_only_suppresses_native_display() {
        use std::sync::{Arc, mpsc};
        use std::time::Duration;
        use tauminus_app::ports::JournalItem;
        use tauminus_domain::agent_journal::Position;
        use tauminus_domain::agent_launch::LaunchToken;
        use tauminus_domain::agent_status::{Evidence, HookReport, HostTime, InputKind, Stamp};
        use tauminus_domain::settings::Scope;
        use tauminus_domain::{RuntimeId, RuntimeInstance};

        let (app, _scratch) = crate::ipc_tests::app("quiet-agent-mark");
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
        let next = |watcher: &mut Watcher, list: &mut tauminus_app::agents::AgentList| {
            let event = tauri::async_runtime::block_on(async {
                tokio::time::timeout(timeout, list.next())
                    .await
                    .unwrap()
                    .unwrap()
            });
            let shown = Arc::clone(&shown);
            watcher.observe(app.handle(), event, move |_, key, title, _, _| {
                shown.lock().unwrap().push((key, title));
            });
        };
        next(&mut watcher, &mut list);
        for (id, quiet) in [(1u8, true), (2, false)] {
            let key = SessionKey::new(
                HostRef::Local,
                RuntimeInstance::tmux(42, 1000),
                RuntimeId::parse(&format!("${id}")).unwrap(),
            );
            let agent = LaunchToken::from_bytes([id; 16]);
            let settings = app.state::<Settings>();
            tauri::async_runtime::block_on(settings.book().unwrap().write(
                &Scope::App,
                "notify.quiet",
                Value::Bool(quiet),
            ))
            .unwrap();
            sessions
                .discovered(key.clone(), Some(agent.clone()), None, None)
                .unwrap();
            next(&mut watcher, &mut list);
            let before = marks.recv_timeout(timeout).unwrap();
            assert_ne!(before["row"]["activity"], "needsInput");

            sessions.journal(
                &HostRef::Local,
                JournalItem::Evidence {
                    agent,
                    evidence: Evidence::Hook(
                        Stamp {
                            seq: 1,
                            at: HostTime(10),
                        },
                        HookReport::NeedsInput(Some(InputKind::Permission)),
                    ),
                    position: Position {
                        generation: 1,
                        offset: u64::from(id),
                    },
                    restart: 0,
                },
            );
            next(&mut watcher, &mut list);
            let delivery = watcher
                .timers
                .remove(&key)
                .expect("input schedules a delivery decision");
            tauri::async_runtime::block_on(async {
                tokio::time::timeout(timeout, delivery)
                    .await
                    .unwrap()
                    .unwrap()
            });

            let row = marks.recv_timeout(timeout).unwrap()["row"].clone();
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
                    [(view, "Tauminus - Needs input".to_owned())]
                );
            }
        }
    }

    #[test]
    fn os_body_contains_only_host_and_project_labels() {
        assert_eq!(agent_body("production", "Billing"), "production / Billing");
        assert_eq!(agent_body("workers\nwest", "Build"), "workers west / Build");
    }
}

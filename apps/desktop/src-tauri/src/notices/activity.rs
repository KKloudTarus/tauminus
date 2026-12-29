// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Device settings for notifications from transfers and connection changes.
use std::sync::Arc;
use tauminus_app::Files;
use tauminus_app::notify::TransferNotice;
use tauminus_domain::HostId;
use tauminus_domain::settings::Value;
use tauri::{AppHandle, Manager, Runtime};

use crate::agents::AgentKeyView;

/// Shows a native notice. A click on it opens `agent`, where it names one.
pub(crate) fn show<R: Runtime>(
    app: &AppHandle<R>,
    title: &str,
    body: &str,
    sound: bool,
    agent: Option<&AgentKeyView>,
) -> tauri_plugin_notification::Result<()> {
    #[cfg(target_os = "macos")]
    if super::mac::show(title, body, sound, agent) {
        return Ok(());
    }
    let mut item = builder(app, title, body, sound);
    if let Some(key) = agent {
        item = item.extra("agentSession", key);
    }
    item.show()
}

/// As [`show`], for a run found in a terminal: a click focuses its pane where
/// the plugin reports clicks.
pub(crate) fn show_observed<R: Runtime>(
    app: &AppHandle<R>,
    title: &str,
    body: &str,
    sound: bool,
    run: &impl serde::Serialize,
) -> tauri_plugin_notification::Result<()> {
    #[cfg(target_os = "macos")]
    if super::mac::show(title, body, sound, None) {
        return Ok(());
    }
    builder(app, title, body, sound)
        .extra("observedRun", run)
        .show()
}

fn builder<R: Runtime>(
    app: &AppHandle<R>,
    title: &str,
    body: &str,
    sound: bool,
) -> tauri_plugin_notification::NotificationBuilder<R> {
    use tauri_plugin_notification::NotificationExt as _;
    let item = app.notification().builder().title(title).body(body);
    if sound {
        item.sound(if cfg!(windows) { "Default" } else { "default" })
    } else {
        item
    }
}

pub(crate) fn event<R: Runtime>(
    app: &AppHandle<R>,
    setting: &'static str,
    host: Option<&HostId>,
    status: &'static str,
) {
    let settings = app.state::<crate::settings::Settings>();
    let Ok(book) = settings.book() else { return };
    if !tauminus_app::notify::permitted(book, setting, host) {
        return;
    }
    let sound = matches!(book.get("notify.sound", None), Ok((Value::Bool(true), _)));
    let body = host.map_or("This computer", HostId::as_str).to_owned();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let body = super::notice_text(&body, 120, cfg!(target_os = "linux"));
        if let Err(error) = show(&app, status, &body, sound, None) {
            tracing::warn!(%error,"could not show activity notification");
        }
    });
}

fn transfer_title(notice: TransferNotice) -> &'static str {
    match notice {
        TransferNotice::Completed => "Transfer completed",
        TransferNotice::CompletedWithWarning => "Transfer completed. Check the transfer queue.",
        TransferNotice::Failed => "Transfer failed",
    }
}

pub(crate) fn transfers<R: Runtime>(app: AppHandle<R>) {
    let mut events = app.state::<Arc<Files>>().notice_events();
    tauri::async_runtime::spawn(async move {
        loop {
            match events.recv().await {
                Ok((host, notice)) => {
                    event(
                        &app,
                        "notify.transfer",
                        host.as_ref(),
                        transfer_title(notice),
                    );
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// One passive observer for each generation of a saved host link, shared across webview subscriptions.
#[derive(Default)]
pub(crate) struct Links(
    std::sync::Mutex<
        std::collections::HashMap<HostId, (u64, tauri::async_runtime::JoinHandle<()>)>,
    >,
);
impl Links {
    pub(crate) fn follow<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        host: &HostId,
        saved: &crate::host_links::SavedLinks,
    ) {
        use tauminus_app::host_links::LinkStatus;
        let Some((mut link, generation)) = saved.status_with_incarnation(host) else {
            return;
        };
        let mut current = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        current.retain(|_, (_, task)| !task.inner().is_finished());
        if current
            .get(host)
            .is_some_and(|(known, _)| *known == generation)
        {
            return;
        }
        if let Some((_, old)) = current.remove(host) {
            old.abort();
        }
        let device = app.clone();
        let key = host.clone();
        let task = tauri::async_runtime::spawn(async move {
            let mut previous = None;
            loop {
                let state = match &*link.borrow_and_update() {
                    LinkStatus::Connected
                    | LinkStatus::Syncing
                    | LinkStatus::StateUnavailable(_) => Some(true),
                    lost if lost.is_lost() => Some(false),
                    _ => None,
                };
                if let Some(up) = state
                    && previous.replace(up).is_some_and(|old| old != up)
                {
                    event(
                        &device,
                        "notify.connection",
                        Some(&key),
                        if up {
                            "Host reconnected"
                        } else {
                            "Host disconnected"
                        },
                    );
                }
                if link.changed().await.is_err() {
                    break;
                }
            }
        });
        current.insert(host.clone(), (generation, task));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_completion_with_a_warning_directs_the_user_to_the_queue() {
        assert_eq!(
            transfer_title(TransferNotice::Completed),
            "Transfer completed"
        );
        assert_eq!(
            transfer_title(TransferNotice::CompletedWithWarning),
            "Transfer completed. Check the transfer queue."
        );
        assert_eq!(transfer_title(TransferNotice::Failed), "Transfer failed");
    }
}

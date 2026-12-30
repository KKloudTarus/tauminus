// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Device settings for notifications from transfers and connection changes.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tauminus_app::Files;
use tauminus_app::host_links::LinkStatus;
use tauminus_app::notify::{FinishedTransfers, TransferEvents};
use tauminus_domain::HostId;
use tauminus_domain::settings::Value;
use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::agents::Clicked;

/// The least time between two transfer notices, and between two connection
/// notices, about one host (spec 17).
const INTERVAL: Duration = Duration::from_secs(5);

/// Shows a native notice. A click on it opens `agent`, where it names one.
pub(crate) fn show<R: Runtime>(
    app: &AppHandle<R>,
    title: &str,
    body: &str,
    sound: bool,
    agent: Option<&Clicked>,
) -> tauri_plugin_notification::Result<()> {
    #[cfg(target_os = "macos")]
    if super::mac::show(title, body, sound, agent) {
        return Ok(());
    }
    let item = builder(app, title, body, sound);
    match agent {
        Some(Clicked::Agent(key)) => item.extra("agentSession", key),
        Some(Clicked::Observed(run)) => item.extra("observedRun", run),
        None => item,
    }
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

/// Whether the settings allow a notice about `host` now.
fn permitted<R: Runtime>(app: &AppHandle<R>, setting: &'static str, host: Option<&HostId>) -> bool {
    app.state::<crate::settings::Settings>()
        .book()
        .is_ok_and(|book| tauminus_app::notify::permitted(book, setting, host))
}

/// Shows a notice about `host`, if the settings allow it and it is still
/// `current` once those before it were shown. Returns whether the system took it.
async fn event<R: Runtime>(
    app: AppHandle<R>,
    setting: &'static str,
    host: Option<HostId>,
    title: String,
    current: impl FnOnce() -> bool + Send + 'static,
) -> bool {
    let shown = tauri::async_runtime::spawn_blocking(move || {
        app.state::<super::Notices>().show(|| {
            if !permitted(&app, setting, host.as_ref()) || !current() {
                return None;
            }
            let settings = app.state::<crate::settings::Settings>();
            let sound = settings.book().is_ok_and(|book| {
                matches!(book.get("notify.sound", None), Ok((Value::Bool(true), _)))
            });
            let host = super::host_label(&app, host.as_ref());
            let body = super::notice_text(&host, super::BODY_CHARS, cfg!(target_os = "linux"));
            Some((title, body, sound))
        })
    })
    .await;
    match shown {
        Ok(Some(Ok(()))) => return true,
        Ok(None) => {}
        Ok(Some(Err(error))) => tracing::warn!(%error, "could not show activity notification"),
        Err(error) => tracing::warn!(%error, "activity notification task failed"),
    }
    false
}

fn transfer_title(group: FinishedTransfers) -> String {
    let title = match (group.total, group.failed) {
        (1, 0) => "Transfer completed".to_owned(),
        (total, 0) => format!("{total} transfers completed"),
        (1, _) => "Transfer failed".to_owned(),
        (total, failed) if failed == total => format!("{total} transfers failed"),
        (total, failed) => format!("{failed} of {total} transfers failed"),
    };
    if group.warned {
        format!("{title}. Check the transfer queue.")
    } else {
        title
    }
}

pub(crate) fn transfers<R: Runtime>(app: AppHandle<R>) {
    let device = app.clone();
    let events = app
        .state::<Arc<Files>>()
        .notice_events(move |host| permitted(&device, "notify.transfer", host));
    tauri::async_runtime::spawn(group_transfers(events, move |host, title| {
        transfer_event(app.clone(), host, title)
    }));
}

/// Shows a notice about transfers of `host`, unless that was deleted since
/// they ended: only its internal id would be left to name it by.
fn transfer_event<R: Runtime>(
    app: AppHandle<R>,
    host: Option<HostId>,
    title: String,
) -> impl Future<Output = bool> {
    let (device, about) = (app.clone(), host.clone());
    event(app, "notify.transfer", host, title, move || {
        about.is_none_or(|id| {
            let hosts = device.state::<crate::hosts::Hosts>();
            hosts.book().is_ok_and(|book| book.label(&id).is_some())
        })
    })
}

/// One notice for all transfers of a host that end within [`INTERVAL`] of
/// the first, or later but before the notice. Those that end while `show`
/// waits its turn are told [`INTERVAL`] after it returned true, since the
/// host has a notice then. O(hosts with unread transfers) per notice.
async fn group_transfers<F: Future<Output = bool>>(
    mut events: TransferEvents,
    show: impl Fn(Option<HostId>, String) -> F,
) {
    while let Some((host, group)) = events.recv(INTERVAL).await {
        if show(host.clone(), transfer_title(group)).await {
            events.wait_again(host.as_ref());
        }
    }
}

/// Where a link is and what its reader may still tell the user.
#[derive(Debug, Default)]
struct LinkState {
    /// Connected or lost; `None` before the first of them.
    current: Option<bool>,
    /// The last state shown, or where the link began. `None` once a change
    /// was kept from the user, who then does not know what came of it.
    told: Option<bool>,
    /// The current state, if the notice about it was allowed when it came.
    allowed: Option<bool>,
    /// Counts the changes, so a late answer is not taken for a newer one.
    changes: u64,
}

impl LinkState {
    fn untold(&self) -> Option<bool> {
        self.allowed.filter(|up| self.told != Some(*up))
    }
}

/// A change the reader is about to show, which may wait for other notices.
struct LinkNotice {
    up: bool,
    state: Arc<Mutex<LinkState>>,
}

impl LinkNotice {
    /// Whether the user should still be told of it, counting it as told if so.
    /// Called right before it is shown.
    fn claim(self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let current = state.untold() == Some(self.up);
        if current {
            state.told = Some(self.up);
        }
        current
    }
}

/// Notes the changes between connected and lost for a reader that may fall behind.
struct LinkChanges {
    state: Arc<Mutex<LinkState>>,
    wake: mpsc::Sender<()>,
    permitted: Box<dyn Fn() -> bool + Send + Sync>,
}

impl Drop for LinkChanges {
    /// The saved host is gone, so a notice that still waits concerns nobody.
    fn drop(&mut self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.allowed = None;
    }
}

struct LinkReader {
    state: Arc<Mutex<LinkState>>,
    woken: mpsc::Receiver<()>,
}

fn link_changes(permitted: impl Fn() -> bool + Send + Sync + 'static) -> (LinkChanges, LinkReader) {
    let state = Arc::<Mutex<LinkState>>::default();
    let (wake, woken) = mpsc::channel(1);
    let changes = LinkChanges {
        state: Arc::clone(&state),
        wake,
        permitted: Box::new(permitted),
    };
    (changes, LinkReader { state, woken })
}

impl LinkChanges {
    /// Whether a notice is allowed is settled here, as the status is published.
    fn publish(&self, status: &LinkStatus) {
        let up = match status {
            LinkStatus::Connected | LinkStatus::Syncing | LinkStatus::StateUnavailable(_) => true,
            lost if lost.is_lost() => false,
            _ => return,
        };
        {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let before = state.current.replace(up);
            if before == Some(up) {
                return;
            }
            state.changes += 1;
            if before.is_none() {
                // Where the link began is no change.
                state.told = Some(up);
            } else if (self.permitted)() {
                state.allowed = Some(up);
            } else {
                state.allowed = None;
                state.told = None;
            }
        }
        // A full channel already holds a wakeup that the reader will read.
        let _ = self.wake.try_send(());
    }
}

impl LinkReader {
    fn lock(&self) -> MutexGuard<'_, LinkState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Shows the changes. After a notice the next one waits for [`INTERVAL`]
    /// and then says how the link is by that time, or nothing if the user was
    /// told that last. `show` claims the notice, then returns whether it was
    /// shown: one that is out of date by then, or that the settings or the system
    /// refused, holds back no other. A link ends only with its saved host, and
    /// what was still waiting then concerns nobody.
    async fn report<F: Future<Output = bool>>(mut self, show: impl Fn(LinkNotice) -> F) {
        let mut next = Instant::now();
        loop {
            let waits = self.lock().untold().is_some();
            tokio::select! {
                // The end of the link is read before the end of the wait.
                biased;
                woken = self.woken.recv() => {
                    if woken.is_none() {
                        break;
                    }
                }
                () = tokio::time::sleep_until(next), if waits => {
                    let (untold, change) = {
                        let state = self.lock();
                        (state.untold(), state.changes)
                    };
                    let Some(up) = untold else { continue };
                    let state = Arc::clone(&self.state);
                    if show(LinkNotice { up, state }).await {
                        next = Instant::now() + INTERVAL;
                        continue;
                    }
                    let mut state = self.lock();
                    // Else it was out of date, and what the user knows is unchanged.
                    if state.told == Some(up) || state.untold() == Some(up) {
                        if state.changes == change {
                            state.allowed = None;
                        }
                        state.told = None;
                    }
                }
            }
        }
    }
}

fn link_event<R: Runtime>(
    app: AppHandle<R>,
    host: HostId,
    notice: LinkNotice,
) -> impl Future<Output = bool> {
    let title = if notice.up {
        "Host reconnected"
    } else {
        "Host disconnected"
    };
    event(
        app,
        "notify.connection",
        Some(host),
        title.to_owned(),
        move || notice.claim(),
    )
}

/// One passive observer for each generation of a saved host link, shared across webview subscriptions.
#[derive(Default)]
pub(crate) struct Links(Mutex<HashMap<HostId, (u64, tauri::async_runtime::JoinHandle<()>)>>);
impl Links {
    pub(crate) fn follow<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        host: &HostId,
        saved: &crate::host_links::SavedLinks,
    ) {
        let Some((_, generation)) = saved.status_with_incarnation(host) else {
            return;
        };
        let mut current = self.0.lock().unwrap_or_else(PoisonError::into_inner);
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
        let (settings, about) = (app.clone(), host.clone());
        let (changes, reader) =
            link_changes(move || permitted(&settings, "notify.connection", Some(&about)));
        saved.observe(host, Box::new(move |status| changes.publish(status)));
        let (device, key) = (app.clone(), host.clone());
        let task = tauri::async_runtime::spawn(
            reader.report(move |notice| link_event(device.clone(), key.clone(), notice)),
        );
        current.insert(host.clone(), (generation, task));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::ready;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use std::sync::mpsc::{Receiver, channel};

    use tauminus_app::notify::{TransferNotice, transfer_notices};
    use tauminus_domain::ConnectionErrorClass;
    use tauminus_domain::settings::Scope;

    fn ended(notices: &[TransferNotice]) -> String {
        let mut group = FinishedTransfers::default();
        for notice in notices {
            group.add((*notice).into());
        }
        transfer_title(group)
    }

    #[test]
    fn a_title_counts_the_failures_and_only_a_warning_directs_the_user_to_the_queue() {
        use TransferNotice::{Completed, CompletedWithWarning, Failed};
        for (notices, title) in [
            (&[Completed][..], "Transfer completed"),
            (
                &[CompletedWithWarning],
                "Transfer completed. Check the transfer queue.",
            ),
            (&[Failed], "Transfer failed"),
            (&[Completed, Completed], "2 transfers completed"),
            (&[Failed, Failed], "2 transfers failed"),
            (
                &[CompletedWithWarning, Failed, Completed],
                "1 of 3 transfers failed. Check the transfer queue.",
            ),
        ] {
            assert_eq!(ended(notices), title);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn many_finished_transfers_of_a_host_raise_one_notice_that_counts_the_failure() {
        let muted = Arc::new(AtomicBool::new(true));
        let mute = Arc::clone(&muted);
        let gone = HostId::parse("gone").unwrap();
        let muted_host = gone.clone();
        let (ends, events) =
            transfer_notices(move |host| !(mute.load(Relaxed) && host == Some(&muted_host)));
        let (shown, notices) = channel();
        tokio::spawn(group_transfers(events, move |host, title| {
            ready(shown.send((host, title)).is_ok())
        }));
        // The host is deleted right after, and its mute with it.
        ends.send(Some(gone), TransferNotice::Failed);
        tokio::time::sleep(Duration::from_millis(20)).await;
        muted.store(false, Relaxed);
        let web = HostId::parse("web").unwrap();
        for n in 0..200 {
            let end = if n == 70 {
                TransferNotice::Failed
            } else {
                TransferNotice::Completed
            };
            ends.send(Some(web.clone()), end);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // Another host and this computer have groups of their own.
        let db = HostId::parse("db").unwrap();
        ends.send(Some(db.clone()), TransferNotice::Failed);
        ends.send(None, TransferNotice::Completed);
        assert!(notices.try_recv().is_err());
        tokio::time::sleep(INTERVAL * 2).await;
        let group = |host: &HostId, title: &str| (Some(host.clone()), title.to_owned());
        assert_eq!(
            notices.try_iter().collect::<Vec<_>>(),
            [
                group(&web, "1 of 200 transfers failed"),
                group(&db, "Transfer failed"),
                (None, "Transfer completed".to_owned()),
            ]
        );
        // The next one opens a new group.
        ends.send(Some(web.clone()), TransferNotice::Completed);
        tokio::time::sleep(INTERVAL * 2).await;
        assert_eq!(
            notices.try_iter().collect::<Vec<_>>(),
            [group(&web, "Transfer completed")]
        );
    }

    fn lost() -> LinkStatus {
        LinkStatus::Unreachable {
            since_ms: 0,
            reason: "gone".into(),
            class: ConnectionErrorClass::NetworkOrDns,
        }
    }

    const NONE: [bool; 0] = [];

    /// The states reported for a link that starts connected.
    fn follow() -> (LinkChanges, Receiver<bool>) {
        let (link, reports, _) = follow_with_quiet_mode();
        (link, reports)
    }

    /// As [`follow`], with a switch that keeps notices from the user.
    fn follow_with_quiet_mode() -> (LinkChanges, Receiver<bool>, Arc<AtomicBool>) {
        let (shown, reports) = channel();
        let quiet = Arc::<AtomicBool>::default();
        let silent = Arc::clone(&quiet);
        let permitted = move || !silent.load(Relaxed);
        let (link, reader) = link_changes(permitted.clone());
        link.publish(&LinkStatus::Connected);
        tokio::spawn(reader.report(move |notice| {
            let up = notice.up;
            ready(permitted() && notice.claim() && shown.send(up).is_ok())
        }));
        (link, reports, quiet)
    }

    async fn after(wait: Duration, reports: &Receiver<bool>) -> Vec<bool> {
        tokio::time::sleep(wait).await;
        reports.try_iter().collect()
    }

    #[tokio::test(start_paused = true)]
    async fn a_flapping_host_raises_few_notices_and_the_last_state_is_reported() {
        const SOON: Duration = Duration::from_millis(100);
        let (link, reports) = follow();
        assert_eq!(after(INTERVAL, &reports).await, NONE);
        // A first drop is told at once.
        link.publish(&lost());
        assert_eq!(after(SOON, &reports).await, [false]);
        // It comes back and drops 20 times within two seconds.
        for _ in 0..20 {
            link.publish(&LinkStatus::Connected);
            assert_eq!(after(SOON / 2, &reports).await, NONE);
            link.publish(&lost());
            assert_eq!(after(SOON / 2, &reports).await, NONE);
        }
        // It ends as the user was told, then comes back for good.
        assert_eq!(after(INTERVAL, &reports).await, NONE);
        link.publish(&LinkStatus::Connected);
        assert_eq!(after(SOON, &reports).await, [true]);
        // A drop right after that waits, and is not lost.
        link.publish(&lost());
        assert_eq!(after(SOON, &reports).await, NONE);
        assert_eq!(after(INTERVAL, &reports).await, [false]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drop_in_quiet_mode_does_not_hide_the_one_after_it() {
        const SOON: Duration = Duration::from_millis(100);
        let (link, reports, quiet) = follow_with_quiet_mode();
        assert_eq!(after(SOON, &reports).await, NONE);
        quiet.store(true, Relaxed);
        link.publish(&lost());
        assert_eq!(after(SOON, &reports).await, NONE);
        quiet.store(false, Relaxed);
        // The drop in quiet mode is not told late, nor does it delay the next change.
        assert_eq!(after(SOON, &reports).await, NONE);
        link.publish(&LinkStatus::Connected);
        assert_eq!(after(SOON, &reports).await, [true]);
        link.publish(&lost());
        assert_eq!(after(INTERVAL, &reports).await, [false]);
        assert_eq!(after(INTERVAL * 2, &reports).await, NONE);
        // One that comes in quiet mode during the wait is not told after it.
        link.publish(&LinkStatus::Connected);
        assert_eq!(after(SOON, &reports).await, [true]);
        quiet.store(true, Relaxed);
        link.publish(&lost());
        assert_eq!(after(SOON, &reports).await, NONE);
        quiet.store(false, Relaxed);
        assert_eq!(after(INTERVAL * 2, &reports).await, NONE);
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_allowed_drop_is_reported_after_a_silent_one_in_the_wait() {
        const SECOND: Duration = Duration::from_secs(1);
        let (link, reports, quiet) = follow_with_quiet_mode();
        link.publish(&lost());
        assert_eq!(after(INTERVAL, &reports).await, [false]);
        link.publish(&LinkStatus::Connected);
        assert_eq!(after(SECOND, &reports).await, [true]);
        quiet.store(true, Relaxed);
        link.publish(&lost());
        assert_eq!(after(SECOND, &reports).await, NONE);
        quiet.store(false, Relaxed);
        link.publish(&LinkStatus::Connected);
        assert_eq!(after(SECOND, &reports).await, NONE);
        link.publish(&lost());
        assert_eq!(after(INTERVAL * 2, &reports).await, [false]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_is_silent_if_it_came_so_though_the_reader_was_late() {
        let quiet = Arc::new(AtomicBool::new(true));
        let silent = Arc::clone(&quiet);
        let (link, reader) = link_changes(move || !silent.load(Relaxed));
        let silent = Arc::clone(&quiet);
        let (ends, events) = transfer_notices(move |_| !silent.load(Relaxed));
        link.publish(&LinkStatus::Connected);
        link.publish(&lost());
        ends.send(None, TransferNotice::Failed);
        quiet.store(false, Relaxed);
        ends.send(None, TransferNotice::Completed);
        let (shown, reports) = channel();
        tokio::spawn(reader.report(move |notice| {
            let up = notice.up;
            ready(notice.claim() && shown.send(up).is_ok())
        }));
        let (shown, notices) = channel();
        tokio::spawn(group_transfers(events, move |_, title| {
            ready(shown.send(title).is_ok())
        }));
        assert_eq!(after(INTERVAL * 2, &reports).await, NONE);
        assert_eq!(
            notices.try_iter().collect::<Vec<_>>(),
            ["Transfer completed"]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_notice_does_not_take_an_allowed_change_with_it() {
        let (link, reader) = link_changes(|| true);
        link.publish(&LinkStatus::Connected);
        link.publish(&lost());
        let link = Mutex::new(Some(link));
        let (shown, reports) = channel();
        tokio::spawn(reader.report(move |notice| {
            // The first drop is refused, and the host is back and drops again by then.
            if let Some(link) = link.lock().unwrap().take() {
                link.publish(&LinkStatus::Connected);
                link.publish(&lost());
                std::mem::forget(link);
                return ready(false);
            }
            let up = notice.up;
            ready(notice.claim() && shown.send(up).is_ok())
        }));
        assert_eq!(after(INTERVAL * 2, &reports).await, [false]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_behind_a_held_notice_is_told_an_interval_after_it() {
        let (ends, events) = transfer_notices(|_| true);
        let web = HostId::parse("web").unwrap();
        let db = HostId::parse("db").unwrap();
        let (shown, notices) = channel();
        let start = Instant::now();
        let held = Duration::from_millis(10_400);
        tokio::spawn(group_transfers(events, move |host, title| {
            let shown = shown.clone();
            async move {
                // The notice of another host holds the display until then.
                tokio::time::sleep_until(start + held).await;
                shown.send((host, title, start.elapsed())).is_ok()
            }
        }));
        ends.send(Some(web.clone()), TransferNotice::Completed);
        tokio::time::sleep(INTERVAL + Duration::from_millis(10)).await;
        ends.send(Some(web.clone()), TransferNotice::Failed);
        ends.send(Some(db.clone()), TransferNotice::Failed);
        tokio::time::sleep(INTERVAL * 4).await;
        let told = notices.try_iter().collect::<Vec<_>>();
        let titles: Vec<_> = told
            .iter()
            .map(|(host, title, _)| (host.as_ref(), title.as_str()))
            .collect();
        assert_eq!(
            titles,
            [
                (Some(&web), "Transfer completed"),
                (Some(&db), "Transfer failed"),
                (Some(&web), "Transfer failed"),
            ]
        );
        // Another host does not wait for it.
        assert!(told[1].2 < held + Duration::from_millis(100));
        assert!(told[2].2 >= told[0].2 + INTERVAL);
    }

    #[tokio::test(start_paused = true)]
    async fn a_failure_just_before_a_late_reader_is_in_the_same_notice() {
        for _ in 0..50 {
            let (ends, events) = transfer_notices(|_| true);
            let (shown, notices) = channel();
            tokio::spawn(group_transfers(events, move |_, title| {
                ready(shown.send(title).is_ok())
            }));
            for _ in 0..199 {
                ends.send(None, TransferNotice::Completed);
            }
            tokio::time::sleep(Duration::from_millis(4_995)).await;
            ends.send(None, TransferNotice::Failed);
            // The reader runs again only after the end of the wait.
            tokio::time::advance(Duration::from_millis(10)).await;
            tokio::time::sleep(INTERVAL * 2).await;
            assert_eq!(
                notices.try_iter().collect::<Vec<_>>(),
                ["1 of 200 transfers failed"]
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_at_the_end_of_the_wait_is_read_before_the_notice() {
        const SOON: Duration = Duration::from_millis(100);
        for _ in 0..50 {
            let (link, reports) = follow();
            assert_eq!(after(SOON, &reports).await, NONE);
            link.publish(&lost());
            assert_eq!(after(SOON, &reports).await, [false]);
            link.publish(&LinkStatus::Connected);
            assert_eq!(after(SOON, &reports).await, NONE);
            // Both are ready when the observer runs again.
            tokio::time::advance(INTERVAL).await;
            link.publish(&lost());
            assert_eq!(after(INTERVAL * 2, &reports).await, NONE);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn states_on_the_way_to_a_connection_are_no_change() {
        let (link, reports) = follow();
        for status in [LinkStatus::Syncing, LinkStatus::Connecting] {
            link.publish(&status);
            assert_eq!(after(INTERVAL, &reports).await, NONE);
        }
        link.publish(&LinkStatus::Connected);
        assert_eq!(after(INTERVAL, &reports).await, NONE);
    }

    #[test]
    fn a_notice_about_a_saved_host_shows_its_label() {
        let (app, _dir) = crate::ipc_tests::app("activity-notice-label");
        super::super::agents::tests::enable_os_notices(&app);
        crate::ipc_tests::call(
            &app,
            "host_save",
            serde_json::json!({"host": {"id": "h-1", "label": "Build host", "address": "127.0.0.1"}}),
        )
        .unwrap();
        let (shown, notices) = channel();
        app.state::<super::super::Notices>()
            .set_show(Box::new(move |title, body, _sound| {
                shown.send((title, body)).map_err(|error| error.to_string())
            }));
        let host = HostId::parse("h-1").unwrap();
        for (host, body) in [(Some(host), "Build host"), (None, "This computer")] {
            assert!(tauri::async_runtime::block_on(event(
                app.handle().clone(),
                "notify.connection",
                host,
                "Host disconnected".to_owned(),
                || true,
            )));
            assert_eq!(
                notices.recv_timeout(Duration::from_secs(5)).unwrap(),
                ("Host disconnected".to_owned(), body.to_owned())
            );
        }
    }

    #[test]
    fn a_transfer_of_a_host_deleted_since_raises_no_notice() {
        let (app, _dir) = crate::ipc_tests::app("activity-notice-transfer-deleted");
        super::super::agents::tests::enable_os_notices(&app);
        // Off by default on Windows.
        let settings = app.state::<crate::settings::Settings>();
        let on = settings.book().unwrap();
        tauri::async_runtime::block_on(on.write(&Scope::App, "notify.transfer", Value::Bool(true)))
            .unwrap();
        crate::ipc_tests::call(
            &app,
            "host_save",
            serde_json::json!({"host": {"id": "h-1", "label": "Build host", "address": "127.0.0.1"}}),
        )
        .unwrap();
        let (shown, notices) = channel();
        app.state::<super::super::Notices>()
            .set_show(Box::new(move |_title, body, _sound| {
                shown.send(body).map_err(|error| error.to_string())
            }));
        let show = |host| {
            let title = "Transfer failed".to_owned();
            tauri::async_runtime::block_on(transfer_event(app.handle().clone(), host, title))
        };
        let host = || HostId::parse("h-1").ok();
        assert!(show(host()));
        crate::ipc_tests::call(&app, "host_delete", serde_json::json!({"id": "h-1"})).unwrap();
        assert!(!show(host()));
        assert!(show(None));
        assert_eq!(
            notices.try_iter().collect::<Vec<_>>(),
            ["Build host", "This computer"]
        );
    }

    #[test]
    fn a_drop_the_system_refused_to_show_does_not_hide_the_last_one() {
        let (app, _dir) = crate::ipc_tests::app("activity-notice-refused");
        super::super::agents::tests::enable_os_notices(&app);
        let (asked, mut notices) = mpsc::unbounded_channel();
        let refused = AtomicBool::new(false);
        app.state::<super::super::Notices>()
            .set_show(Box::new(move |title, _, _sound| {
                let shown = refused.swap(true, Relaxed);
                asked
                    .send((title, shown))
                    .map_err(|error| error.to_string())?;
                shown.then_some(()).ok_or_else(|| "busy".to_owned())
            }));
        let handle = app.handle().clone();
        tauri::async_runtime::block_on(async move {
            let (link, reader) = link_changes(|| true);
            link.publish(&LinkStatus::Connected);
            tokio::spawn(reader.report(move |notice| {
                let title = if notice.up { "up" } else { "down" }.to_owned();
                let claim = move || notice.claim();
                event(handle.clone(), "notify.connection", None, title, claim)
            }));
            for (status, title, shown) in [
                (lost(), "down", false),
                (LinkStatus::Connected, "up", true),
                (lost(), "down", true),
            ] {
                link.publish(&status);
                let next = tokio::time::timeout(INTERVAL * 6, notices.recv());
                assert_eq!(next.await.unwrap(), Some((title.to_owned(), shown)));
            }
        });
    }

    #[test]
    fn a_host_muted_while_another_notice_is_shown_raises_none() {
        let (app, _dir) = crate::ipc_tests::app("activity-notice-muted-late");
        super::super::agents::tests::enable_os_notices(&app);
        let set = |scope: Scope, id| {
            tauri::async_runtime::block_on(
                app.state::<crate::settings::Settings>()
                    .book()
                    .unwrap()
                    .write(&scope, id, Value::Bool(true)),
            )
            .unwrap();
        };
        // Off by default on Windows.
        set(Scope::App, "notify.transfer");
        let (shown, notices) = channel();
        let (release, held) = channel::<()>();
        let held = Mutex::new(held);
        app.state::<super::super::Notices>()
            .set_show(Box::new(move |title, _, _sound| {
                shown.send(title).map_err(|error| error.to_string())?;
                // Holds the first one. With nobody to hold it, the next ends at once.
                let _ = held.lock().unwrap().recv();
                Ok(())
            }));
        let host = |id| HostId::parse(id).unwrap();
        let show = |id, setting, title: &str| {
            tauri::async_runtime::spawn(event(
                app.handle().clone(),
                setting,
                Some(host(id)),
                title.to_owned(),
                || true,
            ))
        };
        let first = show("a", "notify.connection", "first");
        assert_eq!(
            notices.recv_timeout(Duration::from_secs(5)).unwrap(),
            "first"
        );
        let late = [
            show("b", "notify.connection", "Host disconnected"),
            show("b", "notify.transfer", "Transfer failed"),
        ];
        let other = show("c", "notify.transfer", "Transfer failed");
        // They wait for the first one by now.
        tauri::async_runtime::block_on(async {
            tokio::time::sleep(Duration::from_millis(100)).await;
        });
        set(Scope::Host(host("b")), "notify.mute");
        drop(release);
        assert!(tauri::async_runtime::block_on(first).unwrap());
        for notice in late {
            assert!(!tauri::async_runtime::block_on(notice).unwrap());
        }
        // The host that is not muted gets its notice.
        assert!(tauri::async_runtime::block_on(other).unwrap());
        assert_eq!(notices.try_iter().collect::<Vec<_>>(), ["Transfer failed"]);
    }

    #[test]
    fn a_drop_that_is_over_or_of_a_deleted_host_raises_none_after_another_notice() {
        for (name, back, deleted) in [
            ("activity-notice-over", true, false),
            ("activity-notice-lasting", false, false),
            ("activity-notice-deleted", false, true),
        ] {
            let (app, _dir) = crate::ipc_tests::app(name);
            super::super::agents::tests::enable_os_notices(&app);
            let (shown, notices) = channel();
            let (release, held) = channel::<()>();
            let held = Mutex::new(held);
            app.state::<super::super::Notices>()
                .set_show(Box::new(move |title, _, _sound| {
                    shown.send(title).map_err(|error| error.to_string())?;
                    // Holds the first one. With nobody to hold it, the next ends at once.
                    let _ = held.lock().unwrap().recv();
                    Ok(())
                }));
            let first = tauri::async_runtime::spawn(event(
                app.handle().clone(),
                "notify.connection",
                None,
                "first".to_owned(),
                || true,
            ));
            let next = |wait| notices.recv_timeout(wait);
            assert_eq!(next(Duration::from_secs(5)).unwrap(), "first");
            let quiet = Arc::<AtomicBool>::default();
            let silent = Arc::clone(&quiet);
            let (link, reader) = link_changes(move || !silent.load(Relaxed));
            link.publish(&LinkStatus::Connected);
            let handle = app.handle().clone();
            let host = HostId::parse("b").unwrap();
            tauri::async_runtime::spawn(
                reader.report(move |notice| link_event(handle.clone(), host.clone(), notice)),
            );
            link.publish(&lost());
            // It waits for the first one by now.
            tauri::async_runtime::block_on(async {
                tokio::time::sleep(Duration::from_millis(100)).await;
            });
            if back {
                quiet.store(true, Relaxed);
                link.publish(&LinkStatus::Connected);
                quiet.store(false, Relaxed);
            }
            let link = (!deleted).then_some(link);
            drop(release);
            assert!(tauri::async_runtime::block_on(first).unwrap());
            let soon = Duration::from_secs(1);
            let Some(link) = link else {
                assert!(next(soon).is_err());
                continue;
            };
            if back {
                assert!(next(soon).is_err());
                // It started no wait, so the next drop is told at once.
                link.publish(&lost());
            }
            assert_eq!(next(soon).unwrap(), "Host disconnected");
            assert!(next(soon / 2).is_err());
        }
    }
}

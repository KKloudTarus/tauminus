// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Device settings for notifications from transfers and connection changes.
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tauminus_app::Files;
use tauminus_app::host_links::LinkStatus;
use tauminus_app::notify::{FinishedTransfers, TransferEvents};
use tauminus_domain::HostId;
use tauminus_domain::settings::Value;
use tauri::{AppHandle, Manager, Runtime};
use tokio::sync::watch;
use tokio::time::Instant;

/// The least time between two transfer notices, and between two connection
/// notices, about one host (spec 17).
const INTERVAL: Duration = Duration::from_secs(5);

pub(crate) fn native<R: Runtime>(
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

/// Shows a notice about `host`, if the settings allow it now. Returns whether
/// they do.
fn event<R: Runtime>(
    app: &AppHandle<R>,
    setting: &'static str,
    host: Option<HostId>,
    title: String,
) -> bool {
    if !permitted(app, setting, host.as_ref()) {
        return false;
    }
    let settings = app.state::<crate::settings::Settings>();
    let Ok(book) = settings.book() else {
        return false;
    };
    let sound = matches!(book.get("notify.sound", None), Ok((Value::Bool(true), _)));
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let host = super::host_label(&app, host.as_ref());
        let body = super::notice_text(&host, super::BODY_CHARS, cfg!(target_os = "linux"));
        if let Some(Err(error)) = app.state::<super::Notices>().show(title, body, sound) {
            tracing::warn!(%error, "could not show activity notification");
        }
    });
    true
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
    let events = app.state::<Arc<Files>>().notice_events();
    let device = app.clone();
    tauri::async_runtime::spawn(group_transfers(
        events,
        move |host| permitted(&device, "notify.transfer", host),
        move |host, title| {
            event(&app, "notify.transfer", host, title);
        },
    ));
}

/// One notice for all transfers of a host that end within [`INTERVAL`] of
/// the first. Those that end while `permitted` refuses are never shown, also
/// when the mute goes with its host before the notice. O(1) amortized per event.
async fn group_transfers(
    mut events: TransferEvents,
    permitted: impl Fn(Option<&HostId>) -> bool,
    show: impl Fn(Option<HostId>, String),
) {
    let mut groups = HashMap::<Option<HostId>, FinishedTransfers>::new();
    // Groups stay open equally long, so the first opened is the first due.
    let mut due = VecDeque::<(Instant, Option<HostId>)>::new();
    loop {
        let next = due.front().map(|(at, _)| *at);
        tokio::select! {
            event = events.recv() => {
                let Some((host, finished)) = event else { break };
                if !permitted(host.as_ref()) {
                    continue;
                }
                let group = groups.entry(host.clone()).or_default();
                if group.total == 0 {
                    due.push_back((Instant::now() + INTERVAL, host));
                }
                group.add(finished);
            }
            () = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                if let Some((_, host)) = due.pop_front()
                    && let Some(group) = groups.remove(&host)
                {
                    show(host, transfer_title(group));
                }
            }
        }
    }
}

/// Reports the changes between connected and lost. After a notice the next
/// one waits for [`INTERVAL`] and then says how the link is by that time, or
/// nothing if that is what was reported last. A change is not shown later if
/// `permitted` refuses when it comes. `show` returns whether the settings
/// still allowed the notice: one they did not holds back no other. A link
/// ends only with its saved host, and what was still waiting then concerns
/// nobody.
async fn report_changes(
    mut link: watch::Receiver<LinkStatus>,
    permitted: impl Fn() -> bool,
    show: impl Fn(bool) -> bool,
) {
    let mut reported = None;
    let mut current = None;
    let mut next = Instant::now();
    loop {
        let seen = match &*link.borrow_and_update() {
            LinkStatus::Connected | LinkStatus::Syncing | LinkStatus::StateUnavailable(_) => {
                Some(true)
            }
            lost if lost.is_lost() => Some(false),
            _ => current,
        };
        if seen != current && !permitted() {
            reported = seen;
        }
        current = seen;
        // The first state is where the link began, which is no change.
        reported = reported.or(current);
        tokio::select! {
            // A change that came with the end of the wait is read first.
            biased;
            changed = link.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            () = tokio::time::sleep_until(next), if reported != current => {
                reported = current;
                if current.is_some_and(&show) {
                    next = Instant::now() + INTERVAL;
                }
            }
        }
    }
}

/// One passive observer for each generation of a saved host link, shared across webview subscriptions.
#[derive(Default)]
pub(crate) struct Links(
    std::sync::Mutex<HashMap<HostId, (u64, tauri::async_runtime::JoinHandle<()>)>>,
);
impl Links {
    pub(crate) fn follow<R: Runtime>(
        &self,
        app: &AppHandle<R>,
        host: &HostId,
        saved: &crate::host_links::SavedLinks,
    ) {
        let Some((link, generation)) = saved.status_with_incarnation(host) else {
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
        let (settings, about) = (app.clone(), host.clone());
        let task = tauri::async_runtime::spawn(report_changes(
            link,
            move || permitted(&settings, "notify.connection", Some(&about)),
            move |up| {
                let title = if up {
                    "Host reconnected"
                } else {
                    "Host disconnected"
                };
                event(
                    &device,
                    "notify.connection",
                    Some(key.clone()),
                    title.to_owned(),
                )
            },
        ));
        current.insert(host.clone(), (generation, task));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
    use std::sync::mpsc::{Receiver, channel};

    use tauminus_app::notify::{TransferNotice, transfer_notices};
    use tauminus_domain::ConnectionErrorClass;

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
        let (ends, events) = transfer_notices();
        let (shown, notices) = channel();
        let gone = HostId::parse("gone").unwrap();
        let muted = Arc::new(AtomicBool::new(true));
        let mute = Arc::clone(&muted);
        let muted_host = gone.clone();
        tokio::spawn(group_transfers(
            events,
            move |host| !(mute.load(Relaxed) && host == Some(&muted_host)),
            move |host, title| shown.send((host, title)).unwrap(),
        ));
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
    fn follow() -> (watch::Sender<LinkStatus>, Receiver<bool>) {
        let (link, reports, _) = follow_with_quiet_mode();
        (link, reports)
    }

    /// As [`follow`], with a switch that keeps notices from the user.
    fn follow_with_quiet_mode() -> (watch::Sender<LinkStatus>, Receiver<bool>, Arc<AtomicBool>) {
        let (link, status) = watch::channel(LinkStatus::Connected);
        let (shown, reports) = channel();
        let quiet = Arc::<AtomicBool>::default();
        let silent = Arc::clone(&quiet);
        let permitted = move || !silent.load(Relaxed);
        tokio::spawn(report_changes(status, permitted.clone(), move |up| {
            permitted() && shown.send(up).is_ok()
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
        link.send_replace(lost());
        assert_eq!(after(SOON, &reports).await, [false]);
        // It comes back and drops 20 times within two seconds.
        for _ in 0..20 {
            link.send_replace(LinkStatus::Connected);
            assert_eq!(after(SOON / 2, &reports).await, NONE);
            link.send_replace(lost());
            assert_eq!(after(SOON / 2, &reports).await, NONE);
        }
        // It ends as the user was told, then comes back for good.
        assert_eq!(after(INTERVAL, &reports).await, NONE);
        link.send_replace(LinkStatus::Connected);
        assert_eq!(after(SOON, &reports).await, [true]);
        // A drop right after that waits, and is not lost.
        link.send_replace(lost());
        assert_eq!(after(SOON, &reports).await, NONE);
        assert_eq!(after(INTERVAL, &reports).await, [false]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_drop_in_quiet_mode_does_not_hide_the_one_after_it() {
        const SOON: Duration = Duration::from_millis(100);
        let (link, reports, quiet) = follow_with_quiet_mode();
        assert_eq!(after(SOON, &reports).await, NONE);
        quiet.store(true, Relaxed);
        link.send_replace(lost());
        assert_eq!(after(SOON, &reports).await, NONE);
        quiet.store(false, Relaxed);
        // The drop in quiet mode is not told late, nor does it delay the next change.
        assert_eq!(after(SOON, &reports).await, NONE);
        link.send_replace(LinkStatus::Connected);
        assert_eq!(after(SOON, &reports).await, [true]);
        link.send_replace(lost());
        assert_eq!(after(INTERVAL, &reports).await, [false]);
        assert_eq!(after(INTERVAL * 2, &reports).await, NONE);
        // One that comes in quiet mode during the wait is not told after it.
        link.send_replace(LinkStatus::Connected);
        assert_eq!(after(SOON, &reports).await, [true]);
        quiet.store(true, Relaxed);
        link.send_replace(lost());
        assert_eq!(after(SOON, &reports).await, NONE);
        quiet.store(false, Relaxed);
        assert_eq!(after(INTERVAL * 2, &reports).await, NONE);
    }

    #[tokio::test(start_paused = true)]
    async fn a_change_at_the_end_of_the_wait_is_read_before_the_notice() {
        const SOON: Duration = Duration::from_millis(100);
        for _ in 0..50 {
            let (link, reports) = follow();
            assert_eq!(after(SOON, &reports).await, NONE);
            link.send_replace(lost());
            assert_eq!(after(SOON, &reports).await, [false]);
            link.send_replace(LinkStatus::Connected);
            assert_eq!(after(SOON, &reports).await, NONE);
            // Both are ready when the observer runs again.
            tokio::time::advance(INTERVAL).await;
            link.send_replace(lost());
            assert_eq!(after(INTERVAL * 2, &reports).await, NONE);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn states_on_the_way_to_a_connection_are_no_change() {
        let (link, reports) = follow();
        for status in [LinkStatus::Syncing, LinkStatus::Connecting] {
            link.send_replace(status);
            assert_eq!(after(INTERVAL, &reports).await, NONE);
        }
        link.send_replace(LinkStatus::Connected);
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
            event(
                app.handle(),
                "notify.connection",
                host,
                "Host disconnected".to_owned(),
            );
            assert_eq!(
                notices.recv_timeout(Duration::from_secs(5)).unwrap(),
                ("Host disconnected".to_owned(), body.to_owned())
            );
        }
    }
}

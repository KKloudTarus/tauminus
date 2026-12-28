// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Notification settings as resolved for the current device and host.
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use tauminus_domain::HostId;
use tauminus_domain::settings::{Value, ValueSource};
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::time::Instant;

/// Transfer outcomes shown by the device. Warning details stay in the queue.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransferNotice {
    Completed,
    CompletedWithWarning,
    Failed,
}

/// How several transfers of one host ended.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FinishedTransfers {
    pub total: usize,
    pub failed: usize,
    /// One of them completed with a warning.
    pub warned: bool,
}

impl FinishedTransfers {
    pub fn add(&mut self, other: Self) {
        self.total += other.total;
        self.failed += other.failed;
        self.warned |= other.warned;
    }
}

impl From<TransferNotice> for FinishedTransfers {
    fn from(notice: TransferNotice) -> Self {
        Self {
            total: 1,
            failed: usize::from(notice == TransferNotice::Failed),
            warned: notice == TransferNotice::CompletedWithWarning,
        }
    }
}

/// Whether a notice about a host, or this computer, is allowed now.
type Permitted = Box<dyn Fn(Option<&HostId>) -> bool + Send + Sync>;

/// What the listener has not read yet: one entry for each host, oldest first.
#[derive(Debug, Default)]
struct Unread {
    /// Each with the time its first transfer ended, or see `wait_again`.
    hosts: VecDeque<(Instant, Option<HostId>)>,
    finished: HashMap<Option<HostId>, FinishedTransfers>,
}

/// Counts finished transfers for a listener that may fall behind.
pub struct TransferNotices {
    unread: Arc<Mutex<Unread>>,
    wake: mpsc::Sender<()>,
    permitted: Permitted,
}

/// Reads the finished transfers, all those of a host since its last read at once.
#[derive(Debug)]
pub struct TransferEvents {
    unread: Arc<Mutex<Unread>>,
    woken: mpsc::Receiver<()>,
}

/// A sender and its listener. Between them they hold one entry for each host
/// and one wakeup, however many transfers end before the listener reads.
/// A result that `permitted` refuses when it comes is not counted.
#[must_use]
pub fn transfer_notices(
    permitted: impl Fn(Option<&HostId>) -> bool + Send + Sync + 'static,
) -> (TransferNotices, TransferEvents) {
    let unread = Arc::new(Mutex::new(Unread::default()));
    let (wake, woken) = mpsc::channel(1);
    let notices = TransferNotices {
        unread: Arc::clone(&unread),
        wake,
        permitted: Box::new(permitted),
    };
    (notices, TransferEvents { unread, woken })
}

impl std::fmt::Debug for TransferNotices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TransferNotices").finish_non_exhaustive()
    }
}

impl TransferNotices {
    /// O(1).
    pub fn send(&self, host: Option<HostId>, notice: TransferNotice) {
        if !(self.permitted)(host.as_ref()) {
            return;
        }
        {
            let mut unread = self.unread.lock().unwrap_or_else(PoisonError::into_inner);
            let Unread { hosts, finished } = &mut *unread;
            finished
                .entry(host)
                .or_insert_with_key(|host| {
                    hosts.push_back((Instant::now(), host.clone()));
                    FinishedTransfers::default()
                })
                .add(notice.into());
        }
        // A full channel already holds a wakeup that the listener will read.
        let _ = self.wake.try_send(());
    }
}

impl TransferEvents {
    fn lock(&self) -> MutexGuard<'_, Unread> {
        self.unread.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn take(&self) -> Option<(Option<HostId>, FinishedTransfers)> {
        let mut unread = self.lock();
        let (_, host) = unread.hosts.pop_front()?;
        let finished = unread.finished.remove(&host)?;
        Some((host, finished))
    }

    /// What ended at `host` since it was read counts as ended now, after the
    /// other hosts, so the next notice about it keeps its distance to the one
    /// just shown. O(hosts).
    pub fn wait_again(&mut self, host: Option<&HostId>) {
        let mut unread = self.lock();
        let Some(at) = unread
            .hosts
            .iter()
            .position(|(_, one)| one.as_ref() == host)
        else {
            return;
        };
        if let Some((_, host)) = unread.hosts.remove(at) {
            unread.hosts.push_back((Instant::now(), host));
        }
    }

    /// The next host whose first unread transfer ended `wait` ago, with all
    /// that ended there by now, or `None` once the queue is gone and all were
    /// read. Cancel safe.
    pub async fn recv(&mut self, wait: Duration) -> Option<(Option<HostId>, FinishedTransfers)> {
        loop {
            let first = self.lock().hosts.front().map(|(at, _)| *at);
            if let Some(first) = first {
                // Only this listener takes entries, so the first stays first.
                tokio::time::sleep_until(first + wait).await;
                return self.take();
            }
            if self.woken.recv().await.is_none() && self.lock().hosts.is_empty() {
                return None;
            }
        }
    }

    /// The next host with finished transfers, without waiting.
    pub fn try_recv(&mut self) -> Result<(Option<HostId>, FinishedTransfers), TryRecvError> {
        loop {
            if let Some(event) = self.take() {
                return Ok(event);
            }
            self.woken.try_recv()?;
        }
    }
}

/// Whether a device may show this kind of OS notification for a host.
#[must_use]
pub fn permitted(
    book: &crate::settings::SettingsBook,
    setting: &str,
    host: Option<&HostId>,
) -> bool {
    let enabled = |id: &str| matches!(book.get(id, host), Ok((Value::Bool(true), _)));
    enabled(setting)
        && enabled("notify.os")
        && !enabled("notify.quiet")
        && !(host.is_some()
            && matches!(
                book.get("notify.mute", host),
                Ok((Value::Bool(true), ValueSource::Host))
            ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_listener_that_falls_behind_reads_one_exact_count_for_each_host() {
        let (notices, mut events) = transfer_notices(|_| true);
        let host = |n: usize| Some(HostId::parse(&format!("h-{n}")).unwrap());
        for n in 0..4_000 {
            let notice = match n % 40 {
                0 => TransferNotice::CompletedWithWarning,
                4 => TransferNotice::Failed,
                _ => TransferNotice::Completed,
            };
            notices.send(host(n % 4), notice);
        }
        {
            let unread = events.unread.lock().unwrap();
            assert_eq!((unread.hosts.len(), unread.finished.len()), (4, 4));
        }
        for n in 0..4 {
            let first = n == 0;
            let expected = FinishedTransfers {
                total: 1_000,
                failed: if first { 100 } else { 0 },
                warned: first,
            };
            assert_eq!(events.recv(Duration::ZERO).await, Some((host(n), expected)));
        }
        assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
        // What ended before the queue went is still read.
        notices.send(None, TransferNotice::Failed);
        drop(notices);
        assert_eq!(
            events.recv(Duration::ZERO).await,
            Some((None, TransferNotice::Failed.into()))
        );
        assert_eq!(events.recv(Duration::ZERO).await, None);
    }

    use crate::settings::{MemorySettingsStore, SettingsBook};
    use crate::state::MemoryStateStore;
    use std::sync::Arc;
    use tauminus_domain::settings::{Registry, Scope};

    #[tokio::test]
    async fn quiet_and_host_mute_use_current_scoped_settings_for_every_notification_kind() {
        let book = SettingsBook::open(
            Registry::builtin(),
            Arc::new(MemorySettingsStore::new()),
            Arc::new(MemoryStateStore::new()),
        )
        .await
        .unwrap();
        let muted = HostId::parse("one").unwrap();
        let other = HostId::parse("two").unwrap();
        book.write(
            &Scope::Host(muted.clone()),
            "notify.mute",
            Value::Bool(true),
        )
        .await
        .unwrap();
        // The OS channel requires explicit opt-in, even for enabled categories.
        for setting in [
            "notify.os",
            "notify.connection",
            "notify.transfer",
            "notify.input",
            "notify.interrupted",
            "notify.failed",
            "notify.completed",
        ] {
            assert!(!permitted(&book, setting, None));
            assert!(!permitted(&book, setting, Some(&other)));
        }
        book.write(&Scope::App, "notify.os", Value::Bool(true))
            .await
            .unwrap();
        assert_eq!(
            permitted(&book, "notify.transfer", Some(&other)),
            !cfg!(windows)
        );
        book.write(&Scope::App, "notify.transfer", Value::Bool(true))
            .await
            .unwrap();
        for setting in [
            "notify.input",
            "notify.failed",
            "notify.interrupted",
            "notify.transfer",
            "notify.connection",
        ] {
            assert!(!permitted(&book, setting, Some(&muted)));
            assert!(permitted(&book, setting, Some(&other)));
        }
        assert!(!permitted(&book, "notify.completed", Some(&other)));
        book.write(
            &Scope::Host(other.clone()),
            "notify.completed",
            Value::Bool(true),
        )
        .await
        .unwrap();
        assert!(permitted(&book, "notify.completed", Some(&other)));
        book.write(&Scope::App, "notify.quiet", Value::Bool(true))
            .await
            .unwrap();
        assert!(!permitted(&book, "notify.input", Some(&other)));
        assert!(!permitted(&book, "notify.failed", None));
        book.write(&Scope::App, "notify.quiet", Value::Bool(false))
            .await
            .unwrap();
        book.write(&Scope::App, "notify.os", Value::Bool(false))
            .await
            .unwrap();
        assert!(!permitted(&book, "notify.connection", Some(&other)));
    }
}

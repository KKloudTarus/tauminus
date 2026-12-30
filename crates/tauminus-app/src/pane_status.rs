// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! What one session's program said about itself with OSC 7501: the one
//! scanner of the session's live output and its [`StatusRecords`].
//!
//! The session's pump scans each batch once: through the observer's feed
//! when the observer owns the pane, so a prompt return ends the reports in
//! output order, and with [`PaneStatus::output`] otherwise, before the taps
//! hear the batch. Whoever follows the pane, the observer or a managed
//! agent's screen model, drains the ordered changes from
//! [`PaneStatus::records`] and keeps no records of its own.
//!
//! A terminal's holder keeps records too and ends its picture of the session
//! with them, after a root `clear`. That picture replaces these records: it
//! is read apart from them, and only a difference becomes a change. A picture
//! with no `clear`, from a holder that keeps none, leaves them as they are.
//! The first picture of a terminal from before this run of the app restores
//! them: what it shows is old news, which no notice tells.
//! A picture of output the session did not have also drops what the live
//! scanner had half read: the rest of that sequence was lost.

use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use tauminus_domain::agent_status::HostTime;
use tauminus_domain::osc_status::{
    AgentQuestion, MAX_CHANGES, OscScanner, OscSignal, StatusRecords, StatusReport, StatusState,
};
use tokio::time::Instant;

/// Arrival and picture origin of each followed report. Gaps have no entry.
pub(crate) type Arrivals = Vec<(Instant, bool)>;

/// The scanner and records of one session.
#[derive(Debug, Default)]
pub struct PaneStatus {
    scanner: Mutex<OscScanner>,
    records: Mutex<StatusRecords>,
    /// Only accessed while holding the records lock.
    arrivals: Option<Mutex<Arrivals>>,
    /// The holder's records in the picture being painted.
    painted: Mutex<Option<Painted>>,
    /// The last picture to end restored a terminal from before this run.
    restored: AtomicBool,
    restored_text: OnceLock<u64>,
    /// No picture and no output came yet of a terminal from before this run:
    /// its first picture restores it.
    awaiting_restore: AtomicBool,
    /// The observer's pane: a program outside the catalog makes no row, so
    /// its reports must not take the records of one that does (#1184).
    listed_only: bool,
}

#[derive(Debug, Default)]
struct Painted {
    /// Its own, so the output's keeps what it has half read.
    scanner: OscScanner,
    records: StatusRecords,
    /// The picture said what the holder has.
    cleared: bool,
    /// It holds a report these records do not take.
    refused: bool,
}

/// One session's status equals only itself.
impl PartialEq for PaneStatus {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for PaneStatus {}

impl PaneStatus {
    /// The status of a pane the observer owns or follows.
    pub(crate) fn observed(followed: bool) -> Self {
        Self {
            listed_only: true,
            arrivals: followed.then(Mutex::default),
            ..Self::default()
        }
    }

    fn takes(&self, report: &StatusReport) -> bool {
        !self.listed_only || report.of_listed_program()
    }

    /// Appends the signals that end in `bytes`, with their offsets. O(n).
    pub(crate) fn scan(&self, bytes: &[u8], found: &mut Vec<(usize, OscSignal)>) {
        lock(&self.scanner).scan(bytes, found);
    }

    /// Takes one report into the records. Returns whether a change now waits
    /// that did not before.
    pub(crate) fn report(&self, report: StatusReport) -> bool {
        if !self.takes(&report) {
            return false;
        }
        let mut records = lock(&self.records);
        let changed = records.apply(report, now());
        if changed {
            self.arrived(false);
        }
        changed
    }

    fn arrived(&self, painted: bool) {
        if let Some(arrivals) = &self.arrivals {
            let mut arrivals = lock(arrivals);
            // The records keep the first MAX_CHANGES reports and the last.
            arrivals.truncate(MAX_CHANGES);
            arrivals.push((Instant::now(), painted));
        }
    }

    pub(crate) fn take_arrivals(&self) -> Arrivals {
        let Some(arrivals) = &self.arrivals else {
            return Vec::new();
        };
        std::mem::take(&mut *lock(arrivals))
    }

    /// Scans a batch of a pane the observer does not own and takes its
    /// reports. Returns whether the batch asked the status query.
    pub fn output(&self, bytes: &[u8]) -> bool {
        let mut found = Vec::new();
        self.scan(bytes, &mut found);
        let mut asked = false;
        for (end, signal) in found {
            match signal {
                OscSignal::StatusQuery => asked = true,
                OscSignal::Status(report) => {
                    lock(&self.records).apply_at(report, now(), end);
                }
                OscSignal::Notification(_) | OscSignal::Bell => {}
            }
        }
        asked
    }

    /// A holder starts to paint the session. A picture it broke off is gone.
    pub(crate) fn repaint_start(&self) {
        *lock(&self.painted) = Some(Painted::default());
    }

    /// Reads a piece of the picture. A query in it is not answered, and its
    /// reports touch no record yet. A question's text is kept only with
    /// `text`, else what [`unread`] leaves of it. O(n).
    pub(crate) fn repaint(&self, bytes: &[u8], text: bool) {
        let mut painted = lock(&self.painted);
        let Some(painted) = painted.as_mut() else {
            return;
        };
        for signal in painted.scanner.feed(bytes) {
            let OscSignal::Status(mut report) = signal else {
                continue;
            };
            painted.cleared |= report.state == StatusState::Clear && report.id.is_none();
            if !self.takes(&report) {
                painted.refused = true;
                continue;
            }
            if !text {
                report.question = report.question.as_ref().map(unread);
            }
            painted.records.apply(report, HostTime(0));
        }
    }

    /// The picture is whole: its records replace these, unless it holds a
    /// report they do not take. The first picture of a terminal from before
    /// this run of the app restores them: what it shows is old news. Returns
    /// whether a change now waits that did not before.
    pub(crate) fn repaint_end(&self) -> bool {
        let restore = self.awaiting_restore.swap(false, Ordering::Relaxed);
        // A later picture leaves a pending screen comparison to the text.
        if restore || self.restored_text.get().is_none() {
            self.restored.store(restore, Ordering::Relaxed);
        }
        let painted = lock(&self.painted).take();
        let Some(painted) = painted.filter(|one| one.cleared && !one.refused) else {
            return false;
        };
        let mut records = lock(&self.records);
        let changed = if restore {
            records.restore(painted.records, now())
        } else {
            records.replace(painted.records, now())
        };
        if changed {
            self.arrived(true);
        }
        changed
    }

    /// `kept`: the session is from before this run of the app, so its first
    /// picture, before any output, restores it.
    pub(crate) fn await_restore(&self, kept: bool) {
        self.awaiting_restore.store(kept, Ordering::Relaxed);
    }

    /// A picture after live output is no restore.
    pub(crate) fn live_output(&self) {
        self.awaiting_restore.store(false, Ordering::Relaxed);
        if self.restored_text.get().is_none() {
            self.restored.store(false, Ordering::Relaxed);
        }
    }

    pub(crate) fn set_restored_text(&self, hash: u64) {
        let _ = self.restored_text.set(hash);
    }

    pub(crate) fn restored_text(&self) -> Option<u64> {
        self.restored_text
            .get()
            .copied()
            .filter(|_| self.restored())
    }

    /// Whether the restore of the first picture is still pending.
    pub fn restored(&self) -> bool {
        self.restored.load(Ordering::Relaxed)
    }

    /// Only the first screen decision on a restored pane is old news.
    pub(crate) fn take_screen_restore(&self) -> bool {
        self.restored.swap(false, Ordering::Relaxed)
    }

    /// The records. Hold the guard only to read or change them.
    pub fn records(&self) -> MutexGuard<'_, StatusRecords> {
        lock(&self.records)
    }

    /// The output goes on after a picture of what the session missed: a
    /// sequence it broke off in is not finished by what comes next.
    pub(crate) fn output_resumed(&self) {
        *lock(&self.scanner) = OscScanner::new();
    }
}

/// Stands for a question where no text is kept: it holds none of its text or
/// keys, and is equal only for the same question.
pub(crate) fn unread(question: &AgentQuestion) -> AgentQuestion {
    let digest = BuildHasherDefault::<DefaultHasher>::default().hash_one(question);
    AgentQuestion {
        text: format!("{digest:016x}"),
        keys: Vec::new(),
    }
}

/// The wall clock in milliseconds, as a change is stamped.
fn now() -> HostTime {
    HostTime(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|since| u64::try_from(since.as_millis()).ok())
            .unwrap_or(0),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The [`ScreenModel`] adapter: a tap on each agent pane's session that
//! hands output to a worker task, which keeps the pane's screen and sends
//! evidence.
//!
//! The tap runs on the session pump and never waits. It queues at most
//! [`QUEUE_BYTES`] of output in at most [`QUEUE_MESSAGES`] messages; past
//! that it drops output and marks the loss. The worker hears of it before
//! anything newer: in the queue ahead of the next message that fits, or,
//! when nothing more comes, from a wake-up once it has read the queue. It
//! then sends [`PaneSignal::Gap`] and starts a blank screen. Memory per
//! pane: the queue, plus one [`PaneScreen`].
//!
//! The screen of a CLI typed by hand is read by the same worker
//! ([`ScreenModel::read`]): it starts from a checkpoint, which does not go
//! through the queue, and takes no reports.
//!
//! OSC 7501 is read by the session's scanner, which keeps the reports in its
//! [`PaneStatus`] before the tap hears the batch. The tap drains the ordered
//! changes there and queues them with the batch, so the worker takes both in
//! the stream's order. Those of output it drops wait in the tap for the next
//! message, or for the queue to empty.

use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use tauminus_app::pane_status::PaneStatus;
use tauminus_app::ports::{
    OutputTap, PaneSignal, ReaderHold, Repaint, ScreenCheckpoint, ScreenModel,
};
use tauminus_domain::agent_status::HostTime;
use tauminus_domain::osc_status::{MAX_CHANGES, StatusChange};
use tauminus_domain::{HostRef, TerminalSize};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc, watch};
use tokio::time::Instant;
use tracing::debug;

use crate::pane::{PaneScreen, Sequence};
use crate::rules::{Change, RuleBook, RuleBookError, RuleSet};
use crate::screen::Screen;

/// Output bytes queued per pane before the tap drops output: the view's
/// own high watermark, so a pane the view keeps up with never loses any.
pub const QUEUE_BYTES: usize = 256 * 1024;
/// Messages queued per pane: output batches and resizes.
pub const QUEUE_MESSAGES: usize = 64;

/// Screen models for agent panes, sharing one rule book.
#[derive(Debug)]
pub struct AgentScreens {
    book: Arc<RwLock<RuleBook>>,
    /// Bumped on each rule change, so workers evaluate again.
    changed: watch::Sender<u64>,
    sequence: Arc<Sequence>,
    runtime: Handle,
}

impl AgentScreens {
    /// Workers run on `runtime`. Report numbers start from the wall clock in
    /// microseconds, above any a previous run of the app gave out.
    pub fn new(book: RuleBook, runtime: Handle) -> Self {
        let first = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(1, |since| {
                u64::try_from(since.as_micros()).unwrap_or(u64::MAX / 2)
            });
        Self {
            book: Arc::new(RwLock::new(book)),
            changed: watch::Sender::new(0),
            sequence: Arc::new(Sequence::new(first)),
            runtime,
        }
    }

    fn edit<T>(
        &self,
        change: impl FnOnce(&mut RuleBook) -> Result<T, RuleBookError>,
    ) -> Result<T, RuleBookError> {
        let result = change(&mut self.book.write().unwrap_or_else(PoisonError::into_inner));
        if result.is_ok() {
            self.changed.send_modify(|n| *n += 1);
        }
        result
    }

    /// See [`RuleBook::update`]. Live panes use the new set from their next
    /// evaluation.
    pub fn update_rules(&self, src: &str) -> Result<Arc<RuleSet>, RuleBookError> {
        // Parsed before the lock: compiling the patterns can take a while,
        // and every pane's evaluation reads the book.
        let set = RuleSet::parse(src)?;
        self.edit(|book| book.update_with(set))
    }

    /// See [`RuleBook::set_override`].
    pub fn set_override(
        &self,
        host: HostRef,
        agent: &str,
        src: &str,
    ) -> Result<Change, RuleBookError> {
        let set = RuleSet::parse_for(agent, src)?;
        self.edit(|book| book.set_override_with(host, agent, set))
    }

    /// See [`RuleBook::clear_override`].
    pub fn clear_override(&self, host: &HostRef, agent: &str) -> bool {
        self.edit(|book| Ok(book.clear_override(host, agent)))
            .unwrap_or(false)
    }

    /// The set in use for `agent` on `host`, and whether it is an override.
    pub fn rules_for(&self, host: &HostRef, agent: &str) -> Option<(Arc<RuleSet>, bool)> {
        read(&self.book).rules_for(host, agent)
    }
}

/// Of the question in its box, or of the whole text without one.
fn text_hash(screen: &Screen) -> u64 {
    let mut text = String::new();
    screen.content(&mut text);
    if let Some(question) = crate::pane::question(&text) {
        return question;
    }
    BuildHasherDefault::<DefaultHasher>::default().hash_one(text)
}

impl ScreenModel for AgentScreens {
    fn screen_hash(&self, size: TerminalSize, contents: &[u8]) -> Option<u64> {
        let mut screen = Screen::new(size);
        screen.feed(contents);
        Some(text_hash(&screen))
    }

    fn watch(
        &self,
        host: &HostRef,
        agent: &str,
        size: TerminalSize,
        signals: mpsc::Sender<PaneSignal>,
        status: Arc<PaneStatus>,
    ) -> Arc<dyn OutputTap> {
        self.open(host, agent, size, signals, status)
    }

    fn read(
        &self,
        host: &HostRef,
        agent: &str,
        from: ScreenCheckpoint,
        signals: mpsc::Sender<PaneSignal>,
    ) -> Arc<dyn OutputTap> {
        let pane = PaneScreen::typed_by_hand(from.size, agent, Arc::clone(&self.sequence));
        self.start(host, agent, pane, from.size, signals, None, Some(from))
    }
}

impl AgentScreens {
    fn open(
        &self,
        host: &HostRef,
        agent: &str,
        size: TerminalSize,
        signals: mpsc::Sender<PaneSignal>,
        status: Arc<PaneStatus>,
    ) -> Arc<PaneTap> {
        // Another program's reports in this pane are not the agent's.
        status.records().expect(agent);
        let pane = PaneScreen::new(size, agent, Arc::clone(&self.sequence));
        self.start(host, agent, pane, size, signals, Some(status), None)
    }

    /// Spawns the worker of `pane` and gives its tap. The worker loads `from`
    /// before it reads the queue.
    #[expect(clippy::too_many_arguments, reason = "the parts of one new pane")]
    fn start(
        &self,
        host: &HostRef,
        agent: &str,
        pane: PaneScreen,
        size: TerminalSize,
        signals: mpsc::Sender<PaneSignal>,
        status: Option<Arc<PaneStatus>>,
        from: Option<ScreenCheckpoint>,
    ) -> Arc<PaneTap> {
        let (queue, messages) = mpsc::channel(QUEUE_MESSAGES);
        let shared = Arc::new(Shared {
            queued: AtomicUsize::new(0),
            inlet: Mutex::new(Inlet {
                queue: Some(queue),
                lost: false,
                picture_dropped: false,
                size,
                owed: Vec::new(),
                picture: None,
            }),
            wake: Notify::new(),
            holds: AtomicU8::new(0),
        });
        let worker = Worker {
            pane,
            from,
            host: host.clone(),
            agent: agent.to_owned(),
            book: Arc::clone(&self.book),
            changed: self.changed.subscribe(),
            messages,
            shared: Arc::clone(&shared),
            signals,
        };
        self.runtime.spawn(worker.run());
        Arc::new(PaneTap { shared, status })
    }
}

#[derive(Debug)]
enum Message {
    Output(Vec<u8>),
    Resize(TerminalSize),
    /// The whole screen, as a restore paints it. `true` for the picture that
    /// restores a terminal from before this run of the app: what it shows is
    /// old news.
    Picture(Vec<u8>, bool),
}

/// One message in the queue.
#[derive(Debug)]
struct Queued {
    /// Output was dropped just before this message: the pane starts over
    /// blank at this size first.
    gap: Option<TerminalSize>,
    /// The status changes up to the end of this message, each with its
    /// offset in the message's output.
    changes: Vec<(usize, StatusChange)>,
    message: Message,
}

/// What the tap and the worker share for one pane.
#[derive(Debug)]
struct Shared {
    /// Output bytes in the queue; the worker takes off what it reads.
    queued: AtomicUsize,
    inlet: Mutex<Inlet>,
    /// Tells an idle worker about a loss or the end of a hold.
    wake: Notify,
    /// The [`ReaderHold`]s that are on.
    holds: AtomicU8,
}

/// The sending end and the loss, under one lock. The tap queues and marks
/// losses under it, and the worker claims a loss under it, so a loss has
/// one place in the stream: before the next message queued after it, or,
/// when none follows, after every message queued before it.
#[derive(Debug)]
struct Inlet {
    /// `None` once ended.
    queue: Option<mpsc::Sender<Queued>>,
    /// Output was dropped and no gap carries it yet.
    lost: bool,
    /// The latest size, for the gap.
    size: TerminalSize,
    /// Status changes no queued message carries yet.
    owed: Vec<(usize, StatusChange)>,
    /// The picture being painted, from its start; `None` past
    /// [`QUEUE_BYTES`].
    picture: Option<Vec<u8>>,
    /// The picture being painted outgrew [`QUEUE_BYTES`]. Its end decides:
    /// one that shows something new is lost output, one that shows what the
    /// pane has is nothing.
    picture_dropped: bool,
}

/// Keeps `changes` for later, behind what `owed` holds. As the records do
/// for one batch, `owed` keeps the first [`MAX_CHANGES`] reports in order;
/// past them only the latest report stays, behind a gap. A `working` said
/// again is no change: it never counts, and of several in a row only the
/// latest time stays. Neither is a report the same as the one just before it,
/// such as a second `clear`, which the records drop only within one batch.
/// So the batches the tap could not queue lose what one batch would. O(n) in
/// the changes.
fn owe(owed: &mut Vec<(usize, StatusChange)>, changes: Vec<(usize, StatusChange)>) {
    // Past the bound once a gap follows the first `MAX_CHANGES` reports:
    // `owed` then ends with that gap and what came latest.
    let (mut kept, mut past) = (0, false);
    for (_, change) in owed.iter() {
        match change {
            StatusChange::Report { .. } => kept += 1,
            StatusChange::Gap if kept >= MAX_CHANGES => past = true,
            StatusChange::Gap | StatusChange::StillWorking { .. } => {}
        }
    }
    for (offset, change) in changes {
        let repeats = matches!(
            (&change, owed.last()),
            (StatusChange::Report { report, .. }, Some((_, StatusChange::Report { report: last, .. })))
                if report == last
        );
        if repeats {
            continue;
        }
        match change {
            StatusChange::StillWorking { .. } => {
                if matches!(owed.last(), Some((_, StatusChange::StillWorking { .. }))) {
                    owed.pop();
                }
                owed.push((offset, change));
            }
            StatusChange::Gap if past => {}
            StatusChange::Gap => {
                past = kept >= MAX_CHANGES;
                owed.push((offset, change));
            }
            StatusChange::Report { .. } if past => {
                // The latest report replaces what followed the gap.
                while owed
                    .last()
                    .is_some_and(|(_, last)| !matches!(last, StatusChange::Gap))
                {
                    owed.pop();
                }
                owed.push((offset, change));
            }
            StatusChange::Report { .. } if kept >= MAX_CHANGES => {
                owed.extend([(offset, StatusChange::Gap), (offset, change)]);
                past = true;
            }
            StatusChange::Report { .. } => {
                kept += 1;
                owed.push((offset, change));
            }
        }
    }
}

/// Changes that belong to no batch still to be read: they come before its text.
fn unplaced(changes: Vec<StatusChange>) -> Vec<(usize, StatusChange)> {
    changes.into_iter().map(|change| (0, change)).collect()
}

/// The tap on one agent pane's session. The worker shares [`Shared`] and
/// with it the queue's sender, so the queue closes when the tap ends or
/// when the last handle to it is dropped, whichever comes first.
#[derive(Debug)]
struct PaneTap {
    shared: Arc<Shared>,
    /// The session's records, drained on its pump; none for a reader of a
    /// CLI typed by hand.
    status: Option<Arc<PaneStatus>>,
}

impl Drop for PaneTap {
    /// A tap dropped without [`OutputTap::end`], as when `set_tap` fails
    /// on a session that already ended: the worker still reads what is
    /// queued and stops.
    fn drop(&mut self) {
        self.end();
    }
}

impl PaneTap {
    /// Marks output lost, with the changes the records hold, and wakes the
    /// worker, which sends the gap once it has read what is queued before.
    fn lose(&self, inlet: &mut Inlet) {
        inlet.lost = true;
        owe(&mut inlet.owed, unplaced(self.drain()));
        self.shared.wake.notify_one();
    }

    /// The status changes the session's records have for this pane.
    fn drain(&self) -> Vec<StatusChange> {
        self.status
            .as_ref()
            .map_or_else(Vec::new, |status| status.records().drain())
    }

    /// As [`Self::drain`], each change with its offset in the batch.
    fn drain_at(&self) -> Vec<(usize, StatusChange)> {
        self.status
            .as_ref()
            .map_or_else(Vec::new, |status| status.records().drain_at())
    }

    /// Queues the message `make` builds, of `bytes` output bytes, carrying
    /// the gap when one is owed, or marks the loss. `make` runs only once
    /// the message has a slot and fits the byte budget, so output that is
    /// dropped is never copied. Never waits on the worker: the lock is held
    /// for O(1) by either side. O(1) plus what `make` costs.
    fn offer(&self, bytes: usize, make: impl FnOnce() -> Message) {
        let shared = &self.shared;
        let mut guard = lock(&shared.inlet);
        // Through a plain reference, so its fields borrow apart.
        let inlet = &mut *guard;
        let Some(queue) = inlet.queue.as_ref() else {
            return;
        };
        let slot = if shared.queued.load(Ordering::Relaxed) + bytes > QUEUE_BYTES {
            None
        } else {
            queue.try_reserve().ok()
        };
        let Some(slot) = slot else {
            // As `lose` does, on the fields apart: the queue is borrowed.
            inlet.lost = true;
            owe(&mut inlet.owed, unplaced(self.drain()));
            shared.wake.notify_one();
            return;
        };
        shared.queued.fetch_add(bytes, Ordering::Relaxed);
        let gap = std::mem::take(&mut inlet.lost).then_some(inlet.size);
        let message = make();
        // A resize comes between batches, and carries none.
        let changes = if matches!(message, Message::Output(_) | Message::Picture(..)) {
            owe(&mut inlet.owed, self.drain_at());
            std::mem::take(&mut inlet.owed)
        } else {
            Vec::new()
        };
        slot.send(Queued {
            gap,
            changes,
            message,
        });
    }
}

impl OutputTap for PaneTap {
    fn output(&self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.offer(bytes.len(), || Message::Output(bytes.to_vec()));
    }

    fn resize(&self, size: TerminalSize) {
        lock(&self.shared.inlet).size = size;
        self.offer(0, || Message::Resize(size));
    }

    /// A picture the screen model takes whole at its end, with the reports
    /// the records took from it. One that shows nothing new is left out,
    /// whatever its size. One past [`QUEUE_BYTES`] that shows something new
    /// is lost output at its end, and the worker hears of it then, before
    /// any more output comes.
    fn repaint(&self, paint: &Repaint) {
        let picture = {
            let mut guard = lock(&self.shared.inlet);
            let inlet = &mut *guard;
            match paint {
                Repaint::Start { .. } => {
                    inlet.picture = Some(Vec::new());
                    inlet.picture_dropped = false;
                    return;
                }
                Repaint::Rows(_) => return,
                Repaint::Bytes(bytes) => {
                    let whole = inlet
                        .picture
                        .as_ref()
                        .is_some_and(|picture| picture.len() + bytes.len() <= QUEUE_BYTES);
                    match inlet.picture.as_mut() {
                        Some(picture) if whole => picture.extend_from_slice(bytes),
                        Some(_) => {
                            inlet.picture = None;
                            inlet.picture_dropped = true;
                        }
                        None => {}
                    }
                    return;
                }
                Repaint::End { same } => {
                    let picture = inlet.picture.take();
                    let dropped = std::mem::take(&mut inlet.picture_dropped);
                    if *same {
                        return;
                    }
                    if dropped {
                        self.lose(inlet);
                        return;
                    }
                    picture
                }
            }
        };
        if let Some(picture) = picture {
            let restore = self.status.as_ref().is_some_and(|status| status.restored());
            self.offer(picture.len(), || Message::Picture(picture, restore));
        }
    }

    /// What the screen shows is unknown: lost output, as at once.
    fn missed(&self) {
        let mut guard = lock(&self.shared.inlet);
        let inlet = &mut *guard;
        inlet.picture = None;
        inlet.picture_dropped = false;
        self.lose(inlet);
    }

    /// The changes wait for the queue to empty, behind what was printed
    /// before them.
    fn reported(&self) {
        owe(&mut lock(&self.shared.inlet).owed, unplaced(self.drain()));
        self.shared.wake.notify_one();
    }

    /// A reader's screen is not the one drawn anew: it is a loss to it. An
    /// agent's pane takes the picture in [`Self::repaint`].
    fn repainted(&self) {
        if self.status.is_none() {
            lock(&self.shared.inlet).lost = true;
            self.shared.wake.notify_one();
        }
    }

    fn hold(&self, why: ReaderHold, held: bool) {
        let holds = &self.shared.holds;
        if held {
            holds.fetch_or(why as u8, Ordering::Release);
        } else if holds.fetch_and(!(why as u8), Ordering::Release) & why as u8 != 0 {
            self.shared.wake.notify_one();
        }
    }

    /// Closes the queue: the worker reads what is in it, sends a gap still
    /// owed, and stops.
    fn end(&self) {
        lock(&self.shared.inlet).queue = None;
    }
}

struct Worker {
    pane: PaneScreen,
    /// The checkpoint to start from.
    from: Option<ScreenCheckpoint>,
    host: HostRef,
    agent: String,
    book: Arc<RwLock<RuleBook>>,
    changed: watch::Receiver<u64>,
    messages: mpsc::Receiver<Queued>,
    shared: Arc<Shared>,
    signals: mpsc::Sender<PaneSignal>,
}

impl Worker {
    async fn run(mut self) {
        let mut restored = self.from.as_ref().and_then(|from| from.restored_text);
        // Larger than the queue may be, so it does not go through it.
        if let Some(from) = self.from.take() {
            self.pane.load(&from);
        }
        let mut out = Vec::new();
        let mut book_open = true;
        let mut was_held = false;
        loop {
            let held = self.shared.holds.load(Ordering::Acquire) != 0;
            if std::mem::replace(&mut was_held, held) && !held {
                // What is queued at the end of a hold is drawn before a wait
                // the hold outlasted counts.
                while let Ok(message) = self.messages.try_recv() {
                    self.apply(message, &mut out);
                }
                self.claim_loss(&mut out);
                if !self.send(&mut out).await {
                    return;
                }
            }
            let due = self.pane.due(Instant::now()).filter(|_| !held);
            tokio::select! {
                // The deadline first, so a flood of output cannot starve
                // the rules.
                biased;
                () = tokio::time::sleep_until(due.unwrap_or_else(Instant::now)), if due.is_some() => {
                    // Put on since the wait was set.
                    if self.shared.holds.load(Ordering::Acquire) != 0 {
                        continue;
                    }
                    let rules = read(&self.book).rules_for(&self.host, &self.agent);
                    let decision = self.pane.evaluate(Instant::now(), now(), rules.as_ref());
                    if let Some(signal) = decision {
                        // Only the question or text of the kept picture is old news.
                        if restored.take().is_some_and(|old| old != text_hash(self.pane.screen()))
                            && self.signals.send(PaneSignal::Restore(false)).await.is_err()
                        {
                            return;
                        }
                        if self.signals.send(signal).await.is_err() {
                            return;
                        }
                    }
                }
                message = self.messages.recv() => {
                    let Some(message) = message else {
                        // Closed and read to the end: a loss after the
                        // last message still gets its gap.
                        self.claim_loss(&mut out);
                        self.send(&mut out).await;
                        break;
                    };
                    self.apply(message, &mut out);
                    self.claim_loss(&mut out);
                    if !self.send(&mut out).await {
                        return;
                    }
                }
                () = self.shared.wake.notified() => {
                    self.claim_loss(&mut out);
                    if !self.send(&mut out).await {
                        return;
                    }
                }
                changed = self.changed.changed(), if book_open => {
                    if changed.is_err() {
                        book_open = false;
                    } else {
                        self.pane.rules_changed();
                    }
                }
                () = self.signals.closed() => return,
            }
        }
        debug!(agent = %self.agent, "agent pane watch ended");
    }

    /// Sends `out`; false when the consumer is gone.
    async fn send(&self, out: &mut Vec<PaneSignal>) -> bool {
        for signal in out.drain(..) {
            if self.signals.send(signal).await.is_err() {
                debug!(agent = %self.agent, "agent pane signals dropped");
                return false;
            }
        }
        true
    }

    /// Takes a loss and status changes no queued message carries, once every
    /// message queued before them has been read. The queue is checked under
    /// the tap's lock, so no message can be queued between the check and the
    /// claim.
    fn claim_loss(&mut self, out: &mut Vec<PaneSignal>) {
        let (gap, changes) = {
            let mut inlet = lock(&self.shared.inlet);
            if (!inlet.lost && inlet.owed.is_empty()) || !self.messages.is_empty() {
                return;
            }
            let gap = std::mem::take(&mut inlet.lost).then_some(inlet.size);
            (gap, std::mem::take(&mut inlet.owed))
        };
        if let Some(size) = gap {
            self.gap(size, out);
        }
        self.take(&[], changes, out);
    }

    /// A batch and its status changes, with the rules of this moment.
    fn take(
        &mut self,
        bytes: &[u8],
        changes: Vec<(usize, StatusChange)>,
        out: &mut Vec<PaneSignal>,
    ) {
        let rules = read(&self.book).rules_for(&self.host, &self.agent);
        let times = (Instant::now(), now());
        self.pane.take(bytes, changes, times, rules.as_ref(), out);
    }

    fn gap(&mut self, size: TerminalSize, out: &mut Vec<PaneSignal>) {
        self.pane.gap(size);
        out.push(PaneSignal::Gap);
    }

    fn apply(&mut self, queued: Queued, out: &mut Vec<PaneSignal>) {
        if let Some(size) = queued.gap {
            self.gap(size, out);
        }
        match queued.message {
            Message::Output(bytes) => {
                self.shared.queued.fetch_sub(bytes.len(), Ordering::Relaxed);
                self.take(&bytes, queued.changes, out);
            }
            Message::Resize(size) => self.pane.resize(size),
            Message::Picture(bytes, restore) => {
                self.shared.queued.fetch_sub(bytes.len(), Ordering::Relaxed);
                let rules = read(&self.book).rules_for(&self.host, &self.agent);
                let times = (Instant::now(), now());
                let changes = queued.changes.into_iter().map(|(_, change)| change);
                let start = out.len();
                self.pane
                    .picture(&bytes, changes.collect(), times, rules.as_ref(), out);
                // A prompt the restored screen shows is old news too.
                if restore {
                    out.insert(start, PaneSignal::Restore(true));
                    out.push(PaneSignal::Restore(false));
                }
            }
        }
    }
}

/// Wall clock time in milliseconds, as the domain stamps reports.
fn now() -> HostTime {
    HostTime(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            }),
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn read(book: &RwLock<RuleBook>) -> std::sync::RwLockReadGuard<'_, RuleBook> {
    book.read().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
mod tests;

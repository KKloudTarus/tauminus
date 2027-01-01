// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The producer's task (issue #1046, ADR 0051): it owns the
//! [`RunTracker`], takes what the session path saw from the [`Feed`]'s
//! queues, makes the reads that fall due through the backend's
//! [`ForegroundProbe`], and keeps the exit waits the tracker asks for.
//!
//! One task per backend, so per probe: at most one read is in flight, and
//! reads are applied in the order they were issued. A read runs on a
//! blocking thread, never on the async workers or a session's pump. Its
//! results, a claim's end, an exit and a resync each go to the hub in one
//! [`ObservationHub::batch`]. Exit waits are registered and dropped
//! outside any batch, since a drop may wait for a running callback.
//!
//! An exit callback only sets its wait's flag and wakes the task: the task
//! then collects every flag that is set, so no exit is lost to a full
//! queue. A session's claim is released at its end, after its wait is
//! dropped. When the feed is gone (the switch is off, or the app is
//! closing) the task drops every wait and ends; a read still running is
//! left to finish and its result is ignored.
//!
//! What found no room in the evidence queue waits beside it. The task takes both
//! together, and also before it applies a read, so a read never decides on less
//! than what had come by then. Before it applies an exit it takes both too, and
//! applies the ending run's reports first. What an ended command left goes first, then a
//! resync, and older evidence of its pane is then passed over. A session that ended
//! is forgotten only once what it queued before its end is applied.
//!
//! Times are milliseconds since the task started, as the tracker takes
//! them; evidence keeps the time the session path saw it.
//!
//! The changes of a pane's OSC 7501 records go to the bound run of their
//! command, each in a batch of its own, so every one is published in order.
//! With no such run they stay in the records until the tracker binds one
//! (ADR 0051).
//!
//! The screen of a bound run is read while its program does not report
//! itself with OSC 7501: the task asks the session for a reader
//! ([`ScreenSlot`]) and applies what it says. The reader goes with the run,
//! its generation and the pane, and with each report the run takes, which
//! forgets what the screen said. After a `clear` the next one waits for
//! [`CLEAR_READ_MS`](super::engine::CLEAR_READ_MS), on the timer that ends
//! followed runs. One that lost output, or got no checkpoint,
//! is replaced after [`RESTART_AFTER_MS`], and until the new one speaks the run
//! takes no automatic input. A run shown as a badge, such as a
//! one-shot command, has no reader, nor has a stale run while the shell's prompt
//! stands between it and the terminal. From a return to the prompt until a read
//! finds the run again the reader decides nothing and nothing it says counts.
//!
//! A followed pane, one with no process to read, has none of the above: its
//! reports go to the hub, and a timer of its own ends a run after a `clear`,
//! whatever read is in flight. A lost connection marks its run stale and
//! stops that clock until the session is reached again.
//!
//! [`Feed`]: super::feed::Feed

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tauminus_domain::agent_status::Evidence as AgentEvidence;
use tauminus_domain::osc_status::StatusChange;
use tauminus_domain::{HostRef, SessionId};
use tokio::sync::{Notify, mpsc};
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::ObservationHub;
use super::engine::{Action, Evidence, Probe, RunTracker};
use super::feed::{FeedQueues, Lifecycle, Observed, ScreenSlot};
use crate::pane_status::Arrivals;
use crate::ports::{
    ExitWatch, ExitWatchError, ForegroundProbe, ForegroundRead, PaneSignal, ProcessIdentity,
    ReadFailure, ReaderHold, RunGeneration, ScreenModel, WaitEnd,
};

/// How long after a reader broke off a new one starts, so that a flood of
/// output cannot have a checkpoint taken over and over.
pub const RESTART_AFTER_MS: u64 = 1000;
/// Signals queued from the readers, and by each of them.
const SIGNALS: usize = 64;

/// A signal of the reader numbered `.1` on session `.0`.
type FromReader = (SessionId, u64, PaneSignal);

/// The reader of one pane's screen.
struct Reader {
    generation: RunGeneration,
    number: u64,
    screen: Arc<ScreenSlot>,
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.screen.stop();
    }
}

/// The producer's task for one backend. [`run`](Self::run) it on the
/// runtime.
pub struct Driver {
    hub: Arc<ObservationHub>,
    probe: Arc<dyn ForegroundProbe>,
    queues: FeedQueues,
    tracker: RunTracker,
    epoch: Instant,
    watches: HashMap<SessionId, Watch>,
    exits: Arc<Notify>,
    /// What reads screens; none reads none.
    model: Option<Arc<dyn ScreenModel>>,
    /// The screen of each tracked session.
    screens: HashMap<SessionId, Arc<ScreenSlot>>,
    readers: HashMap<SessionId, Reader>,
    readers_made: u64,
    heard: (mpsc::Sender<FromReader>, mpsc::Receiver<FromReader>),
    /// The number of each tracked pane's last resync, 0 for a followed one.
    /// Older evidence of the pane counts no more, and a pane not here has ended.
    resynced: HashMap<SessionId, u64>,
    /// Link changes to apply in arrival order with each pane's reports.
    links: HashMap<SessionId, VecDeque<(Instant, bool)>>,
    /// Sessions that ended, forgotten once what they queued before is applied.
    ending: Vec<SessionId>,
}

impl std::fmt::Debug for Driver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Driver")
            .field("watches", &self.watches.len())
            .finish_non_exhaustive()
    }
}

/// A registered exit wait and what its callback said.
struct Watch {
    generation: RunGeneration,
    process: ProcessIdentity,
    ended: Arc<OnceLock<WaitEnd>>,
    /// Dropping it unregisters the wait.
    _wait: Box<dyn ExitWatch>,
}

/// A batch of reads on its blocking thread.
type Reading = JoinHandle<Vec<ForegroundRead>>;

impl Driver {
    pub fn new(
        hub: Arc<ObservationHub>,
        probe: Arc<dyn ForegroundProbe>,
        queues: FeedQueues,
    ) -> Self {
        Self {
            hub,
            probe,
            queues,
            tracker: RunTracker::new(),
            epoch: Instant::now(),
            watches: HashMap::new(),
            exits: Arc::new(Notify::new()),
            model: None,
            screens: HashMap::new(),
            readers: HashMap::new(),
            readers_made: 0,
            heard: mpsc::channel(SIGNALS),
            resynced: HashMap::new(),
            links: HashMap::new(),
            ending: Vec::new(),
        }
    }

    /// Reads the screens of bound runs with `model` (ADR 0051).
    #[must_use]
    pub fn with_screens(mut self, model: Arc<dyn ScreenModel>) -> Self {
        let _ = self.queues.updates.model.set(Arc::downgrade(&model));
        self.model = Some(model);
        self
    }

    /// Runs until the feed is gone.
    pub async fn run(mut self) {
        let timer = tokio::time::sleep_until(self.epoch);
        tokio::pin!(timer);
        // Apart from the reads' timer, which is off while a read is out.
        let ending = tokio::time::sleep_until(self.epoch);
        tokio::pin!(ending);
        let mut reading: Option<(Vec<Probe>, Reading)> = None;
        let mut evidence_open = true;
        loop {
            // Whatever the last turn did to the runs, their readers follow.
            self.follow_screens();
            let due = if reading.is_none() {
                self.tracker.next_due()
            } else {
                None
            };
            if let Some(due) = due {
                timer
                    .as_mut()
                    .reset(self.epoch + Duration::from_millis(due));
            }
            let end = self.tracker.next_end();
            if let Some(end) = end {
                ending
                    .as_mut()
                    .reset(self.epoch + Duration::from_millis(end));
            }
            tokio::select! {
                biased;
                item = self.queues.lifecycle.recv() => match item {
                    Some(item) => {
                        self.lifecycle(item);
                        if !self.ending.is_empty() || !self.links.is_empty() {
                            self.catch_up(None);
                        }
                    }
                    None => break,
                },
                () = self.exits.notified() => self.collect_exits(),
                reads = async {
                    match reading.as_mut() {
                        Some((_, handle)) => handle.await,
                        None => std::future::pending().await,
                    }
                }, if reading.is_some() => {
                    if let Some((probes, _)) = reading.take() {
                        self.applied(probes, reads.ok());
                    }
                }
                // Before evidence: a busy queue must not hold reads back.
                // The timer is off while a read is in flight, so it cannot
                // starve the queue in turn.
                () = &mut timer, if due.is_some() => {
                    reading = self.issue();
                }
                () = &mut ending, if end.is_some() => self.end_due(),
                Some(signal) = self.heard.1.recv() => self.screen_signal(signal),
                () = self.queues.updates.come() => self.catch_up(None),
                item = self.queues.evidence.recv(), if evidence_open => match item {
                    Some(item) => self.catch_up(Some(item)),
                    None => evidence_open = false,
                },
            }
        }
        self.shutdown();
    }

    fn now(&self) -> u64 {
        self.ms(Instant::now())
    }

    fn ms(&self, at: Instant) -> u64 {
        u64::try_from(at.saturating_duration_since(self.epoch).as_millis()).unwrap_or(u64::MAX)
    }

    fn lifecycle(&mut self, item: Lifecycle) {
        match item {
            Lifecycle::Track {
                session,
                root,
                generation,
                at,
                status,
                screen,
            } => {
                self.screens.insert(session, screen);
                self.resynced.insert(session, 0);
                self.tracker.track(session, root, generation);
                self.tracker.keep(session, status);
                // A new local session starts with every mode off. The picture of
                // a kept one says which are on, and comes as evidence.
                let at = self.ms(at);
                self.tracker
                    .evidence(session, Evidence::Attach { interactive: false }, at);
            }
            Lifecycle::Follow {
                session,
                generation,
                status,
            } => {
                // It never resyncs; its items count from here on.
                self.resynced.insert(session, 0);
                self.tracker.follow(session, generation, status);
            }
            Lifecycle::Link { session, up, at } => {
                self.links.entry(session).or_default().push_back((at, up));
            }
            // What its last output said comes first, such as the `done` of a
            // run whose terminal closed with it.
            Lifecycle::Ended { session } => self.ending.push(session),
        }
    }

    fn apply_link(&mut self, session: SessionId, at: Instant, up: bool) {
        let at = self.ms(at);
        let tracker = &mut self.tracker;
        self.hub.batch(|batch| tracker.link(batch, session, up, at));
    }

    fn apply_links_through(&mut self, session: SessionId, at: Instant) {
        while let Some(links) = self.links.get_mut(&session)
            && let Some(&(when, up)) = links.front()
            && when <= at
        {
            links.pop_front();
            self.apply_link(session, when, up);
        }
    }

    /// Applies link changes after the last report and forgets sessions that ended.
    fn finish_drain(&mut self) {
        for (session, links) in std::mem::take(&mut self.links) {
            for (at, up) in links {
                self.apply_link(session, at, up);
            }
        }
        for session in std::mem::take(&mut self.ending) {
            self.resynced.remove(&session);
            let actions = self.tracker.forget(session);
            self.perform(actions);
            self.readers.remove(&session);
            self.screens.remove(&session);
            // The wait is gone first; the claim, whatever it was, goes.
            self.hub.release(session);
        }
    }

    /// Applies everything there is by now.
    fn catch_up(&mut self, first: Option<Observed>) {
        for item in self.waiting(first) {
            self.observed(item);
        }
        self.finish_drain();
    }

    /// Takes everything there is by now, in the order to apply it: `first`,
    /// which is off the evidence queue already, the rest of the queue, and
    /// what waits beside it. Claims and ends are applied here.
    fn waiting(&mut self, first: Option<Observed>) -> Vec<Observed> {
        // Counted before the updates are taken: a resync that came before one
        // of these items is among them then.
        let queued = self.queues.evidence.len();
        let mut updates = self.queues.updates.take();
        // A pane's claim was sent before anything else of it.
        while let Ok(item) = self.queues.lifecycle.try_recv() {
            self.lifecycle(item);
        }
        // What an ended command left goes before a resync looks for the next.
        let mut items: Vec<Observed> = updates
            .iter_mut()
            .flat_map(|pane| pane.cleared.drain(..))
            .collect();
        items.extend(updates.iter_mut().filter_map(|pane| pane.resync.take()));
        items.extend(first);
        for _ in 0..queued {
            let Ok(item) = self.queues.evidence.try_recv() else {
                break;
            };
            items.push(item);
        }
        items.extend(updates.into_iter().filter_map(|pane| pane.report));
        items
    }

    fn observed(&mut self, item: Observed) {
        let (Observed::Evidence { session, .. }
        | Observed::Resync { session, .. }
        | Observed::Status { session, .. }
        | Observed::Cleared { session, .. }) = item;
        // The session may have ended.
        let Some(resynced) = self.resynced.get_mut(&session) else {
            return;
        };
        match item {
            // A resync stands for it.
            Observed::Evidence { number, .. } if number < *resynced => {}
            Observed::Evidence {
                session,
                evidence,
                at,
                ..
            } => {
                let at = self.ms(at);
                if !self.tracker.follows(session) {
                    self.tracker.evidence(session, evidence, at);
                } else if evidence == Evidence::PromptReturn {
                    let tracker = &mut self.tracker;
                    self.hub.batch(|batch| tracker.end_followed(batch, session));
                }
            }
            Observed::Resync {
                session,
                number,
                interactive,
                prompted,
                at,
            } => {
                *resynced = number;
                // A bound run is checked by a read, as at attach: the same
                // process keeps it, and another agent ends it. Any other
                // program makes it stale, if the shell was at its prompt since.
                // Without one, what was lost may have left the tracker's
                // own state wrong, so it starts over.
                if self.tracker.bound(session).is_none() {
                    let actions = {
                        let tracker = &mut self.tracker;
                        self.hub.batch(|batch| tracker.reset(batch, session))
                    };
                    self.perform(actions);
                }
                if let Some(prompted) = prompted {
                    let prompted = self.ms(prompted);
                    self.tracker.came_back(session, prompted);
                }
                let at = self.ms(at);
                self.tracker
                    .evidence(session, Evidence::Attach { interactive }, at);
            }
            Observed::Status {
                session,
                command,
                at,
                ..
            } => {
                let at = self.ms(at);
                let (changes, arrivals) = self.tracker.drain_reports(session, command, at);
                self.apply_reports(session, command, changes, arrivals);
            }
            Observed::Cleared {
                session,
                command,
                changes,
                arrivals,
                ..
            } => {
                // Only to a run of the command that ended, or a followed pane.
                if self.tracker.runs(session, command) || self.tracker.follows(session) {
                    self.apply_reports(session, command, changes, arrivals);
                }
            }
        }
    }

    /// Starts and ends readers so that each pane whose screen is to be read
    /// has one for its run. O(panes).
    fn follow_screens(&mut self) {
        let Some(model) = &self.model else {
            return;
        };
        for (&session, screen) in &self.screens {
            // Also when the report is withdrawn again by now.
            if self.tracker.take_reread(session) {
                self.readers.remove(&session);
            }
            let want = self.tracker.screen_to_read(session);
            let has = self.readers.get(&session).map(|reader| reader.generation);
            let at_prompt = self.tracker.at_prompt(session);
            if want.map(|(generation, _)| generation) == has {
                if let Some(reader) = screen.reader() {
                    reader.hold(ReaderHold::Prompt, at_prompt);
                }
                continue;
            }
            // The old one ends before a new one is asked for.
            self.readers.remove(&session);
            // At the shell's prompt a new one waits for the read.
            let Some((generation, cli)) = want.filter(|_| !at_prompt) else {
                continue;
            };
            self.readers_made += 1;
            let number = self.readers_made;
            let (signals, received) = mpsc::channel(SIGNALS);
            let (model, cli) = (Arc::clone(model), cli.as_str().to_owned());
            screen.read(Box::new(move |from| {
                model.read(&HostRef::Local, &cli, from, signals)
            }));
            tokio::spawn(forward(received, self.heard.0.clone(), session, number));
            let screen = Arc::clone(screen);
            let reader = Reader {
                generation,
                number,
                screen,
            };
            self.readers.insert(session, reader);
        }
    }

    /// What a reader says, if it is still the pane's.
    fn screen_signal(&mut self, (session, number, signal): FromReader) {
        // What the session path saw before the reader did counts first, such
        // as the shell back at its prompt.
        self.catch_up(None);
        self.follow_screens();
        let Some(reader) = self
            .readers
            .get(&session)
            .filter(|reader| reader.number == number)
        else {
            return;
        };
        let (signal, another) = match signal {
            PaneSignal::AnotherQuestion { evidence, rule } => {
                let rule = Some(rule);
                (PaneSignal::Evidence { evidence, rule }, true)
            }
            other => (other, false),
        };
        match signal {
            PaneSignal::Evidence {
                evidence: AgentEvidence::Screen(stamp, report),
                rule,
            } => {
                let Some((generation, process, _)) = self.tracker.bound(session) else {
                    return;
                };
                if generation != reader.generation {
                    return;
                }
                // It takes this for told, so another reads the screen once
                // the run is found again.
                if self.tracker.at_prompt(session) {
                    self.readers.remove(&session);
                    return;
                }
                // A pane the hub let go of since takes nothing.
                let restored = self.tracker.take_screen_restore(session);
                self.hub.batch(|batch| {
                    if another {
                        let _ = batch.asks_again(session, generation, process);
                    }
                    let applied =
                        batch.screen_report(session, generation, process, report, stamp, rule);
                    if restored && applied.is_ok() {
                        let _ = batch.restored(session, generation, process);
                    }
                });
            }
            PaneSignal::Restore(false) => {
                self.tracker.take_screen_restore(session);
            }
            // Its screen is not whole: another starts from a checkpoint.
            PaneSignal::Gap => {
                let generation = reader.generation;
                self.readers.remove(&session);
                self.tracker.rest(session, self.now() + RESTART_AFTER_MS);
                let _ = self
                    .hub
                    .batch(|batch| batch.screen_gap(session, generation));
            }
            _ => {}
        }
    }

    fn apply_reports(
        &mut self,
        session: SessionId,
        command: u64,
        changes: Vec<StatusChange>,
        arrivals: Arrivals,
    ) {
        let mut arrivals = arrivals.into_iter();
        for change in changes {
            let (at, painted) = if matches!(change, StatusChange::Report { .. }) {
                arrivals.next().map_or((0, false), |(at, painted)| {
                    self.apply_links_through(session, at);
                    (self.ms(at), painted)
                })
            } else {
                (0, false)
            };
            let now = self.now();
            let tracker = &mut self.tracker;
            self.hub.batch(|batch| {
                if tracker.follows(session) {
                    tracker.follow_report(batch, session, command, change, painted, at);
                } else {
                    tracker.apply_report(batch, session, change, now);
                }
            });
        }
    }

    fn end_due(&mut self) {
        let now = self.now();
        self.catch_up(None);
        let tracker = &mut self.tracker;
        self.hub.batch(|batch| tracker.end_due(batch, now));
    }

    /// Issues the reads due now as one batch on a blocking thread.
    fn issue(&mut self) -> Option<(Vec<Probe>, Reading)> {
        let probes = self.tracker.due(self.now());
        if probes.is_empty() {
            return None;
        }
        let roots: Vec<_> = probes.iter().map(|probe| probe.root).collect();
        let probe = Arc::clone(&self.probe);
        let handle = tokio::task::spawn_blocking(move || probe.read(&roots));
        Some((probes, handle))
    }

    /// Applies a batch's reads in one hub batch. A read that did not come
    /// back (the thread panicked, or the adapter returned too few) failed.
    fn applied(&mut self, probes: Vec<Probe>, reads: Option<Vec<ForegroundRead>>) {
        self.catch_up(None);
        let now = self.now();
        let mut reads = reads.unwrap_or_default().into_iter();
        let actions = {
            let tracker = &mut self.tracker;
            self.hub.batch(|batch| {
                let mut actions = Vec::new();
                for probe in probes {
                    let read = reads
                        .next()
                        .unwrap_or(ForegroundRead::Failed(ReadFailure::Snapshot));
                    actions.extend(tracker.apply(batch, probe, read, now));
                }
                actions
            })
        };
        self.perform(actions);
    }

    /// Takes every wait that ended and applies the exits. A lost wait goes
    /// the way of one that could not be registered.
    fn collect_exits(&mut self) {
        let ended: Vec<(SessionId, WaitEnd)> = self
            .watches
            .iter()
            .filter_map(|(session, watch)| Some((*session, *watch.ended.get()?)))
            .collect();
        if ended.is_empty() {
            return;
        }
        // What an ending run said counts before its end. All else comes after,
        // as an exit also ends what had been seen of a next command.
        let (last, rest): (Vec<_>, Vec<_>) =
            self.waiting(None).into_iter().partition(|item| match item {
                Observed::Status { session, .. } | Observed::Cleared { session, .. } => {
                    ended.iter().any(|(ending, _)| ending == session)
                }
                Observed::Evidence { .. } | Observed::Resync { .. } => false,
            });
        for item in last {
            self.observed(item);
        }
        for (session, end) in ended {
            let Some(watch) = self.watches.remove(&session) else {
                continue;
            };
            let Watch {
                generation,
                process,
                ..
            } = watch;
            // The wait is over: dropping it returns at once.
            drop(watch);
            let now = self.now();
            let actions = {
                let tracker = &mut self.tracker;
                self.hub.batch(|batch| match end {
                    WaitEnd::Exited => tracker.exited(batch, session, generation, process, now),
                    WaitEnd::Lost => {
                        let error = ExitWatchError::Failed(ReadFailure::Identity);
                        tracker.watch_failed(batch, session, generation, process, error, now)
                    }
                })
            };
            self.perform(actions);
        }
        for item in rest {
            self.observed(item);
        }
        self.finish_drain();
    }

    /// Registers and drops exit waits, outside any hub batch. A failed
    /// registration goes back to the tracker, which may ask for more.
    fn perform(&mut self, actions: Vec<Action>) {
        let mut work = VecDeque::from(actions);
        while let Some(action) = work.pop_front() {
            match action {
                Action::DropWatch { session } => {
                    self.watches.remove(&session);
                }
                Action::WatchExit {
                    session,
                    generation,
                    process,
                } => {
                    self.watches.remove(&session);
                    let ended = Arc::new(OnceLock::new());
                    let callback = {
                        let ended = Arc::clone(&ended);
                        let exits = Arc::clone(&self.exits);
                        Box::new(move |end| {
                            let _ = ended.set(end);
                            exits.notify_one();
                        })
                    };
                    match self.probe.watch_exit(process, callback) {
                        Ok(wait) => {
                            self.watches.insert(
                                session,
                                Watch {
                                    generation,
                                    process,
                                    ended,
                                    _wait: wait,
                                },
                            );
                        }
                        Err(error) => {
                            let now = self.now();
                            let tracker = &mut self.tracker;
                            let more = self.hub.batch(|batch| {
                                tracker
                                    .watch_failed(batch, session, generation, process, error, now)
                            });
                            // Before the rest, in the order the tracker
                            // gave them.
                            for action in more.into_iter().rev() {
                                work.push_front(action);
                            }
                        }
                    }
                }
            }
        }
    }

    /// The feed is gone: every wait goes, and every pane it tracked is
    /// released, so no claim outlives the task.
    fn shutdown(&mut self) {
        self.finish_drain();
        let actions = self.tracker.shutdown();
        let sessions: Vec<SessionId> = actions
            .iter()
            .filter_map(|action| match action {
                Action::DropWatch { session } => Some(*session),
                Action::WatchExit { .. } => None,
            })
            .collect();
        self.perform(actions);
        self.watches.clear();
        self.readers.clear();
        for session in sessions {
            self.hub.release(session);
        }
    }
}

/// Passes one reader's signals on. Once its output was lost, or its tap is
/// gone with no checkpoint, it says so and ends.
async fn forward(
    mut from: mpsc::Receiver<PaneSignal>,
    to: mpsc::Sender<FromReader>,
    session: SessionId,
    number: u64,
) {
    while let Some(signal) = from.recv().await {
        if signal == PaneSignal::Gap {
            break;
        }
        if to.send((session, number, signal)).await.is_err() {
            return;
        }
    }
    let _ = to.send((session, number, PaneSignal::Gap)).await;
}

#[cfg(test)]
mod tests;

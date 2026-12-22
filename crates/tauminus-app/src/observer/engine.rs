// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The producer's decisions (issue #1046, ADR 0051): when to read a pane's
//! root, what a read means for its run, and when to stop.
//!
//! [`RunTracker`] does no I/O and reads no clock. Its caller, the
//! observer's task, feeds it evidence from the session path with the time
//! in milliseconds, asks it which reads fall [`due`](RunTracker::due),
//! runs them through [`ForegroundProbe::read`] off the async workers, and
//! hands the results back to [`apply`](RunTracker::apply) inside one
//! [`ObservationHub::batch`]. Exit waits are the caller's too: the tracker
//! says when to register or drop one ([`Action`]) and takes their
//! outcomes through [`exited`](RunTracker::exited) and
//! [`watch_failed`](RunTracker::watch_failed).
//!
//! # Reads
//!
//! Evidence opens a window of probes at [`PROBES_MS`] after it. A window
//! already open is kept: an Enter in a TUI, or a burst of them, never
//! restarts it. A pane with a fresh run never opens a window for a submit:
//! it makes one check read [`CHECK_MS`] later, at most once per
//! [`CHECK_SPACING_MS`], so a read failure, a stopped job or a missed exit
//! shows at the next Enter without polling the TUI. A fresh mode edge asks
//! for a read within [`MODE_EDGE_MS`]. Reads due within [`COALESCE_MS`] of
//! each other leave together, one process list for the batch. The first
//! idle read is inconclusive; the window stops at a bound run, a verified
//! prompt return, or its last probe. Nothing reads an idle shell outside a
//! window.
//!
//! # Binding
//!
//! A run binds when the same verified identity is read twice, the second
//! read issued at least [`MIN_APART_MS`] after the first was applied (a
//! confirming read [`CONFIRM_MS`] after the first sample, when the window
//! has none), and the run has interactive evidence of its own: a fresh
//! mode edge after the evidence that opened the window, or, on attach, the
//! PTY's trusted mode state. That evidence lasts only as long as the window
//! it came in. Modes the shell inherited count for nothing.
//!
//! # Generations and failures
//!
//! Each read carries the generation it was issued under. A read, an exit or
//! a watch failure from an older one changes nothing. A failed or
//! unavailable read marks the run stale and retries at [`RETRIES_MS`], then
//! waits for fresh evidence. An exit wait that could not be registered does
//! the same on a counter of its own, and the read that verifies the run
//! again asks for the wait again. Disconnect and suspension, a stopped job
//! included (#1086), are never an exit.
//!
//! [`ForegroundProbe::read`]: crate::ports::ForegroundProbe::read

use std::collections::{BTreeMap, HashMap};

use tauminus_domain::SessionId;

use super::{Batch, Rebound, Rejected, RunStatus};
use crate::ports::{
    Candidate, ExitWatchError, ForegroundRead, ProbeRoot, ProcessIdentity, RunGeneration,
};

/// Probes after evidence, in milliseconds.
pub const PROBES_MS: [u64; 4] = [150, 550, 1300, 2000];
/// A confirming read after a first sample, when the window has none sooner.
pub const CONFIRM_MS: u64 = 350;
/// The least time between the two samples of one identity.
pub const MIN_APART_MS: u64 = 300;
/// How soon a fresh mode edge is read.
pub const MODE_EDGE_MS: u64 = 50;
/// Retries after a failed or unavailable read, then fresh evidence only.
pub const RETRIES_MS: [u64; 3] = [250, 1000, 3000];
/// Reads due this close together leave in one batch.
pub const COALESCE_MS: u64 = 50;
/// The check read after a submit to a pane with a fresh run.
pub const CHECK_MS: u64 = 150;
/// The least time between two submits that each make a check read.
pub const CHECK_SPACING_MS: u64 = 2000;

/// What the session path saw. The time comes with the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// A session attached to the pane. `interactive` is the PTY's trusted
    /// mode state: the shell is in an interactive program's modes now.
    Attach { interactive: bool },
    /// A dropped connection's session was rebound to the pane.
    Reconnect,
    /// The shell accepted a line: CR or LF, typed bytes or a paste.
    Submit,
    /// An OSC 133 boundary the shell already emits.
    Boundary,
    /// An interactive mode changed: the alternate screen, bracketed paste
    /// or a keyboard protocol. `fresh` is false for a mode the shell
    /// inherited, which proves nothing about this run.
    ModeEdge { fresh: bool },
}

/// One read to make. Hand it back with its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    pub session: SessionId,
    pub root: ProbeRoot,
    pub generation: RunGeneration,
    ticket: u64,
    /// When the read was issued: the time passed to [`RunTracker::due`].
    issued: u64,
}

/// What the caller does about exit waits after a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Register a wait for this process. Its outcome comes back through
    /// [`RunTracker::exited`] or [`RunTracker::watch_failed`] with the same
    /// session and generation.
    WatchExit {
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
    },
    /// Drop the session's wait, outside any hub batch.
    DropWatch { session: SessionId },
}

#[derive(Debug)]
struct Pane {
    root: ProbeRoot,
    generation: RunGeneration,
    /// When reads fall due, earliest first.
    due: Vec<u64>,
    /// The ticket of the read in flight, if any.
    in_flight: Option<u64>,
    /// When the window opened; `None` when closed.
    window: Option<u64>,
    /// Interactive evidence for the run being looked for.
    interactive: bool,
    /// A verified identity read once, and when that read was applied.
    pending: Option<(Candidate, u64)>,
    /// The bound run's process and the status last reported for it.
    bound: Option<(ProcessIdentity, RunStatus)>,
    /// Failed reads in a row.
    failures: usize,
    /// The bound run has no exit wait: its registration failed.
    watch_missing: bool,
    /// Failed exit registrations under this generation.
    watch_failures: usize,
    /// When a submit to a fresh run last made a check read.
    last_check: Option<u64>,
    /// When the last fresh mode edge came, even while a run was in front:
    /// a run that replaces it may have caused it.
    last_edge: Option<u64>,
}

impl Pane {
    const fn new(root: ProbeRoot, generation: RunGeneration) -> Self {
        Self {
            root,
            generation,
            due: Vec::new(),
            in_flight: None,
            window: None,
            interactive: false,
            pending: None,
            bound: None,
            failures: 0,
            watch_missing: false,
            watch_failures: 0,
            last_check: None,
            last_edge: None,
        }
    }

    /// Asks for a read at `time`. One due within [`COALESCE_MS`] of it
    /// already serves both, at the earlier of the two times.
    fn at(&mut self, time: u64) {
        if let Some(t) = self
            .due
            .iter_mut()
            .find(|t| t.abs_diff(time) <= COALESCE_MS)
        {
            // The first match is the earliest within reach, so every
            // earlier time is more than COALESCE_MS before `time`.
            *t = (*t).min(time);
            return;
        }
        let i = self.due.partition_point(|&t| t < time);
        self.due.insert(i, time);
    }

    fn open(&mut self, now: u64) {
        if self.window.is_some() {
            return;
        }
        self.window = Some(now);
        for offset in PROBES_MS {
            self.at(now + offset);
        }
    }

    /// A new generation: everything looked for under the old one goes.
    fn advance(&mut self, generation: RunGeneration) {
        self.generation = generation;
        self.due.clear();
        self.in_flight = None;
        self.window = None;
        self.interactive = false;
        self.pending = None;
        self.bound = None;
        self.failures = 0;
        self.watch_missing = false;
        self.watch_failures = 0;
    }

    fn fresh_run(&self) -> bool {
        self.bound.as_ref().is_some_and(|(_, status)| !status.stale)
    }

    /// Closes the window once nothing more is due: a first sample that was
    /// never confirmed, and the window's interactive evidence, are
    /// forgotten with it, and the next evidence opens a new window.
    fn settle(&mut self) {
        if self.due.is_empty() && self.in_flight.is_none() {
            self.window = None;
            self.pending = None;
            self.interactive = false;
        }
    }
}

/// The producer's per-pane decisions (see the module documentation).
#[derive(Debug, Default)]
pub struct RunTracker {
    panes: HashMap<SessionId, Pane>,
    last_ticket: u64,
}

impl RunTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The attach path claimed `session` for the observer at `generation`.
    pub fn track(&mut self, session: SessionId, root: ProbeRoot, generation: RunGeneration) {
        self.panes.insert(session, Pane::new(root, generation));
    }

    /// The attach path rebound `from` to `to` with [`Batch::rebind`], which
    /// returned `rebound`. A run the hub kept stays bound, stale, until a
    /// read verifies it again; the reconnect opens a window for that read.
    pub fn rebind(
        &mut self,
        from: SessionId,
        to: SessionId,
        root: ProbeRoot,
        rebound: Rebound,
        now: u64,
    ) -> Vec<Action> {
        let Rebound { generation, kept } = rebound;
        let old = self.panes.remove(&from);
        let mut pane = Pane::new(root, generation);
        let mut actions = vec![Action::DropWatch { session: from }];
        if kept && let Some((process, mut status)) = old.and_then(|p| p.bound) {
            status.stale = true;
            pane.bound = Some((process, status));
            actions.push(Action::WatchExit {
                session: to,
                generation,
                process,
            });
        }
        self.panes.insert(to, pane);
        self.evidence(to, Evidence::Reconnect, now);
        actions
    }

    /// A reset of the pane, in the hub and here at once: its run goes, a new
    /// generation starts, and nothing is looked for until new evidence.
    pub fn reset(&mut self, batch: &mut Batch<'_>, session: SessionId) -> Vec<Action> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Vec::new();
        };
        match batch.advance(session, pane.generation) {
            Ok(next) => {
                pane.advance(next);
                vec![Action::DropWatch { session }]
            }
            Err(rejected) => self.lost(session, rejected),
        }
    }

    /// The session ended, or the managed path took it over. Drop its wait.
    pub fn forget(&mut self, session: SessionId) -> Vec<Action> {
        if self.panes.remove(&session).is_some() {
            vec![Action::DropWatch { session }]
        } else {
            Vec::new()
        }
    }

    /// The switch went off: every wait goes and no work is left.
    pub fn shutdown(&mut self) -> Vec<Action> {
        self.panes
            .drain()
            .map(|(session, _)| Action::DropWatch { session })
            .collect()
    }

    /// Evidence from the session path at `now`.
    pub fn evidence(&mut self, session: SessionId, evidence: Evidence, now: u64) {
        let Some(pane) = self.panes.get_mut(&session) else {
            return;
        };
        match evidence {
            Evidence::Attach { interactive } => {
                pane.interactive |= interactive;
                pane.open(now);
            }
            Evidence::Reconnect | Evidence::Boundary => pane.open(now),
            // A fresh run in front owns its Enter and its modes: a TUI's
            // input opens no window. A stale one is checked again, so `fg`
            // after Ctrl+Z verifies the stopped run.
            Evidence::Submit if !pane.fresh_run() => pane.open(now),
            Evidence::Submit => {
                if pane
                    .last_check
                    .is_none_or(|at| now >= at + CHECK_SPACING_MS)
                {
                    pane.last_check = Some(now);
                    pane.at(now + CHECK_MS);
                }
            }
            Evidence::ModeEdge { fresh: true } if !pane.fresh_run() => {
                pane.last_edge = Some(now);
                pane.interactive = true;
                pane.open(now);
                pane.at(now + MODE_EDGE_MS);
            }
            Evidence::ModeEdge { fresh: true } => pane.last_edge = Some(now),
            Evidence::ModeEdge { fresh: false } => {}
        }
    }

    /// When the next read falls due, for the caller's timer.
    pub fn next_due(&self) -> Option<u64> {
        self.panes
            .values()
            .filter(|pane| pane.in_flight.is_none())
            .filter_map(|pane| pane.due.first().copied())
            .min()
    }

    /// The reads due at `now`, with every other read due within
    /// [`COALESCE_MS`]: one batch, one process list. A pane with a read in
    /// flight waits for it.
    pub fn due(&mut self, now: u64) -> Vec<Probe> {
        let mut probes = BTreeMap::new();
        for (&session, pane) in &mut self.panes {
            if pane.in_flight.is_some() {
                continue;
            }
            let ready = pane.due.partition_point(|&t| t <= now + COALESCE_MS);
            if ready == 0 {
                continue;
            }
            pane.due.drain(..ready);
            self.last_ticket += 1;
            pane.in_flight = Some(self.last_ticket);
            probes.insert(
                session,
                Probe {
                    session,
                    root: pane.root,
                    generation: pane.generation,
                    ticket: self.last_ticket,
                    issued: now,
                },
            );
        }
        probes.into_values().collect()
    }

    /// Applies one read made for `probe` at `now`. A read for an older
    /// generation, or one no longer awaited, changes nothing.
    pub fn apply(
        &mut self,
        batch: &mut Batch<'_>,
        probe: Probe,
        read: ForegroundRead,
        now: u64,
    ) -> Vec<Action> {
        let session = probe.session;
        let Some(pane) = self.panes.get_mut(&session) else {
            return Vec::new();
        };
        if pane.generation != probe.generation || pane.in_flight != Some(probe.ticket) {
            return Vec::new();
        }
        pane.in_flight = None;
        let mut actions = Vec::new();
        match read {
            ForegroundRead::NoForeground => {
                pane.failures = 0;
                pane.pending = None;
                if pane.bound.is_some() {
                    // A verified prompt return ends the run.
                    match batch.advance(session, pane.generation) {
                        Ok(next) => pane.advance(next),
                        Err(rejected) => return self.lost(session, rejected),
                    }
                    actions.push(Action::DropWatch { session });
                }
                // Otherwise the first idle is inconclusive: the window goes on.
            }
            ForegroundRead::OtherProcess => pane.failures = 0,
            ForegroundRead::Candidate(candidate) => {
                pane.failures = 0;
                match self.candidate(batch, session, candidate, probe.issued, now) {
                    Ok(more) => actions.extend(more),
                    Err(rejected) => return self.lost(session, rejected),
                }
            }
            ForegroundRead::Unavailable(_) | ForegroundRead::Failed(_) => {
                if let Err(rejected) = self.failed(batch, session, now) {
                    return self.lost(session, rejected);
                }
            }
        }
        if let Some(pane) = self.panes.get_mut(&session) {
            pane.settle();
        }
        actions
    }

    fn candidate(
        &mut self,
        batch: &mut Batch<'_>,
        session: SessionId,
        candidate: Candidate,
        issued: u64,
        now: u64,
    ) -> Result<Vec<Action>, Rejected> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Ok(Vec::new());
        };
        let mut actions = Vec::new();
        if let Some((process, status)) = &mut pane.bound {
            if *process == candidate.process {
                // The run is still in front: freshen it and stop reading.
                if status.stale {
                    status.stale = false;
                    batch.report(session, pane.generation, *process, status.clone())?;
                }
                pane.due.clear();
                if pane.watch_missing {
                    pane.watch_missing = false;
                    actions.push(Action::WatchExit {
                        session,
                        generation: pane.generation,
                        process: *process,
                    });
                }
                return Ok(actions);
            }
            // Another identity ends the run; look for the new one, within
            // the same window. A fresh mode edge since it opened is the new
            // run's interactive evidence.
            let opened = pane.window;
            let next = batch.advance(session, pane.generation)?;
            pane.advance(next);
            pane.window = opened;
            pane.interactive =
                opened.is_some_and(|at| pane.last_edge.is_some_and(|edge| edge >= at));
            actions.push(Action::DropWatch { session });
        }
        // The second read must have sampled at least MIN_APART_MS after
        // the first was applied: a slow first read may have sampled late.
        let confirmed = pane
            .pending
            .as_ref()
            .is_some_and(|(first, at)| *first == candidate && issued >= *at + MIN_APART_MS);
        if confirmed && pane.interactive {
            let status = RunStatus::found(candidate.cli.clone());
            batch.report(session, pane.generation, candidate.process, status.clone())?;
            pane.bound = Some((candidate.process, status));
            pane.pending = None;
            pane.due.clear();
            actions.push(Action::WatchExit {
                session,
                generation: pane.generation,
                process: candidate.process,
            });
            return Ok(actions);
        }
        let same = pane
            .pending
            .as_ref()
            .is_some_and(|(first, _)| *first == candidate);
        if !same {
            pane.pending = Some((candidate, now));
        }
        // Confirm unless the window reads again in time anyway. Without
        // interactive evidence, the window's own probes give it a chance
        // to arrive; a confirmation alone cannot supply it.
        let first = pane.pending.as_ref().map_or(now, |(_, at)| *at);
        let confirm = first + CONFIRM_MS;
        let soon = pane
            .due
            .iter()
            .any(|&t| t >= first + MIN_APART_MS && t <= confirm);
        if !confirmed && !soon && pane.interactive {
            pane.at(confirm.max(now + 1));
        }
        Ok(actions)
    }

    fn failed(
        &mut self,
        batch: &mut Batch<'_>,
        session: SessionId,
        now: u64,
    ) -> Result<(), Rejected> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Ok(());
        };
        if let Some((_, status)) = &mut pane.bound
            && !status.stale
        {
            status.stale = true;
            batch.mark_stale(session, pane.generation)?;
        }
        if let Some(&delay) = RETRIES_MS.get(pane.failures) {
            pane.at(now + delay);
        }
        pane.failures += 1;
        Ok(())
    }

    /// A verified exit of `process`, issued under `generation`, from its
    /// wait. One from an older generation changes nothing.
    pub fn exited(
        &mut self,
        batch: &mut Batch<'_>,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
    ) -> Vec<Action> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Vec::new();
        };
        if pane.generation != generation {
            return Vec::new();
        }
        match batch.exited(session, generation, process) {
            Ok(next) => {
                pane.advance(next);
                vec![Action::DropWatch { session }]
            }
            Err(Rejected::IdentityChanged) => Vec::new(),
            Err(rejected) => self.lost(session, rejected),
        }
    }

    /// A wait could not be registered for the run bound under `generation`.
    pub fn watch_failed(
        &mut self,
        batch: &mut Batch<'_>,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
        error: ExitWatchError,
        now: u64,
    ) -> Vec<Action> {
        match error {
            ExitWatchError::Gone => self.exited(batch, session, generation, process),
            ExitWatchError::Unavailable(_) | ExitWatchError::Failed(_) => {
                match self.watch_lost(batch, session, generation, process, now) {
                    Ok(()) => Vec::new(),
                    Err(rejected) => self.lost(session, rejected),
                }
            }
        }
    }

    /// The bound run has no exit wait. It is stale until a read verifies it
    /// again, and that read asks for the wait again. Retries run on their
    /// own counter: a good read resets `failures`, so sharing it would
    /// retry forever. When they run out, the run stays stale and the next
    /// submit makes one more attempt.
    fn watch_lost(
        &mut self,
        batch: &mut Batch<'_>,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
        now: u64,
    ) -> Result<(), Rejected> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Ok(());
        };
        if pane.generation != generation {
            return Ok(());
        }
        let Some((bound, status)) = &mut pane.bound else {
            return Ok(());
        };
        if *bound != process {
            return Ok(());
        }
        pane.watch_missing = true;
        if !status.stale {
            status.stale = true;
            batch.mark_stale(session, generation)?;
        }
        if let Some(&delay) = RETRIES_MS.get(pane.watch_failures) {
            pane.at(now + delay);
        }
        pane.watch_failures += 1;
        Ok(())
    }

    /// The hub no longer lets this pane change: stop work for it.
    fn lost(&mut self, session: SessionId, rejected: Rejected) -> Vec<Action> {
        match rejected {
            Rejected::StaleGeneration | Rejected::IdentityChanged => Vec::new(),
            _ => self.forget(session),
        }
    }

    #[cfg(test)]
    pub(super) fn generation(&self, session: SessionId) -> Option<RunGeneration> {
        self.panes.get(&session).map(|pane| pane.generation)
    }

    #[cfg(test)]
    pub(super) fn reading(&self, session: SessionId) -> bool {
        self.panes
            .get(&session)
            .is_some_and(|pane| pane.window.is_some() || !pane.due.is_empty())
    }
}

#[cfg(test)]
mod tests;

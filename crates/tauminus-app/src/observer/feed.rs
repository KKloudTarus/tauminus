// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The session path's side of the producer (issue #1046, ADR 0051): what a
//! local session tells the observer, and how it gets there without slowing
//! the session.
//!
//! [`Feed`] is set on the [`SessionManager`](crate::SessionManager) once.
//! Each local session claims its pane in the attach path, before its handle
//! reaches the view ([`Feed::attach`]), and a pane the observer owns gets a
//! [`PaneFeed`]. The session calls it with what the view is shown, the
//! same batches the taps hear, and with each write it accepts. It is not a
//! reader of its own and keeps no text: two scanners whose state is a mode
//! and a few bytes find OSC 133 marks ([`MarkScanner`]) and interactive
//! mode switches ([`ModeScanner`]), and a write is only looked at for a
//! line end.
//!
//! A third scanner ([`OscScanner`]) finds OSC 7501 status reports. Only
//! the root record's go on, without any question text: the observer hands
//! them to the pane's bound run, which refuses one that is not its
//! product's (ADR 0051, #1049). Queries, child records, notifications and
//! BEL are not evidence of an observed run's activity and go nowhere.
//!
//! What it finds goes out as [`Observed`] items on one bounded queue
//! ([`EVIDENCE_QUEUE`]), with `try_send`: the pump and the writers never
//! wait for the observer. A full queue loses the item and every later one
//! until a [`Observed::Resync`] fits, which tells the observer to drop the
//! pane's evidence and start again from the modes the output set, so no
//! window opens on half the evidence. Claims and session ends go on a
//! queue of their own that is never full: one item at each end of a
//! session, so it holds at most two per session alive.
//!
//! A mode switched on by a command the shell runs is fresh: one that came
//! after a submit or a command start (OSC 133 `C`), with no prompt return
//! (`D`, or a primary `A`) since. One the shell switched on at its prompt,
//! or before its first command, is inherited, and counts for nothing (a
//! line editor turns bracketed paste on at each prompt). A shell without
//! marks never returns to its prompt here, so after its first command
//! every switch is fresh; the tracker's reads tell its prompt from a CLI.
//!
//! The modes the running command switched on are kept apart from those on
//! at all: a mode one command left on (a CLI killed hard) gives the next
//! command an edge when it switches the mode on again. A program that
//! switches a mode on again while it is on, as a TUI redrawing does, gives
//! none. The set is cleared at each command start and prompt return, so a
//! shell without marks that a CLI left a mode on in gives the next CLI no
//! edge for that mode. A resync reports this set, never the shell's own
//! modes.
//!
//! A lost item is made up for by the next item the session has: a pane
//! whose only evidence was lost waits for its next line, mark or switch.
//!
//! The scanning runs on the session's pump, as the outputs tap's does: it
//! reads each byte once, and copying the output to another task would cost
//! more than reading it. Process reads, matching and IPC stay with the
//! observer's task.

use std::sync::{Arc, Mutex, PoisonError};

use tauminus_domain::interactive_modes::{ModeScanner, Modes, Switch};
use tauminus_domain::osc_status::{OscScanner, OscSignal, StatusReport};
use tauminus_domain::shell_marks::{Mark, MarkScanner, ScanEvent};
use tauminus_domain::{HostRef, SessionId, SessionKind, SessionMeta};
use tokio::sync::mpsc;
use tokio::time::Instant;

use super::engine::Evidence;
use super::{DetectorClaim, ObservationHub, PaneAttach};
use crate::ports::{ConnectionInstance, PaneBinding, ProbeRoot, RunGeneration};

/// Evidence items queued for the observer, across every session.
pub const EVIDENCE_QUEUE: usize = 1024;

/// A session's claim and end, for the observer's task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    /// The observer owns the pane from `generation`. Its session started
    /// `at`, with every interactive mode off.
    Track {
        session: SessionId,
        root: ProbeRoot,
        generation: RunGeneration,
        at: Instant,
    },
    /// The session ended. Its claim, whatever it was, is the observer's to
    /// release.
    Ended { session: SessionId },
}

/// What a session's output or input showed, for the observer's task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    Evidence {
        session: SessionId,
        evidence: Evidence,
        at: Instant,
    },
    /// Evidence for the session was lost to a full queue: drop what the
    /// pane gathered and start again. `interactive` is whether the running
    /// command switched a mode on: the shell's own modes never count.
    Resync {
        session: SessionId,
        interactive: bool,
        at: Instant,
    },
    /// An OSC 7501 report of the root record, with no question text.
    Status {
        session: SessionId,
        report: StatusReport,
        at: Instant,
    },
}

impl Observed {
    pub const fn session(&self) -> SessionId {
        match self {
            Self::Evidence { session, .. }
            | Self::Resync { session, .. }
            | Self::Status { session, .. } => *session,
        }
    }
}

/// The observer task's ends of the queues.
#[derive(Debug)]
pub struct FeedQueues {
    pub lifecycle: mpsc::UnboundedReceiver<Lifecycle>,
    pub evidence: mpsc::Receiver<Observed>,
}

/// Claims local panes as they attach and makes their feeds.
#[derive(Debug)]
pub struct Feed {
    hub: Arc<ObservationHub>,
    lifecycle: mpsc::UnboundedSender<Lifecycle>,
    evidence: mpsc::Sender<Observed>,
}

impl Feed {
    pub fn new(hub: Arc<ObservationHub>) -> (Self, FeedQueues) {
        Self::with_capacity(hub, EVIDENCE_QUEUE)
    }

    pub fn with_capacity(hub: Arc<ObservationHub>, capacity: usize) -> (Self, FeedQueues) {
        let (lifecycle, lifecycle_rx) = mpsc::unbounded_channel();
        let (evidence, evidence_rx) = mpsc::channel(capacity);
        (
            Self {
                hub,
                lifecycle,
                evidence,
            },
            FeedQueues {
                lifecycle: lifecycle_rx,
                evidence: evidence_rx,
            },
        )
    }

    /// Claims the pane of a session attaching now. Only a local session is
    /// claimed: another transport's pane keeps the original path and has no
    /// claim. `None` unless the observer owns the pane; a claimed session
    /// is then reported through [`Self::ended`] all the same.
    pub fn attach(
        &self,
        session: SessionId,
        meta: &SessionMeta,
        root: Option<ProbeRoot>,
    ) -> Option<Arc<PaneFeed>> {
        if meta.kind != SessionKind::Local {
            return None;
        }
        let claim = self.hub.claim(PaneAttach {
            binding: PaneBinding {
                host: HostRef::Local,
                instance: ConnectionInstance::LOCAL,
                session,
                pane: None,
            },
            root,
            managed: meta.agent,
        });
        let (DetectorClaim::Observer { generation }, Some(root)) = (claim, root) else {
            return None;
        };
        let _ = self.lifecycle.send(Lifecycle::Track {
            session,
            root,
            generation,
            at: Instant::now(),
        });
        Some(Arc::new(PaneFeed {
            session,
            evidence: self.evidence.clone(),
            state: Mutex::new(PaneState::default()),
        }))
    }

    /// A session attached while the feed was set ended.
    pub fn ended(&self, session: SessionId, kind: SessionKind) {
        if kind == SessionKind::Local {
            let _ = self.lifecycle.send(Lifecycle::Ended { session });
        }
    }
}

/// Whether a write submits a line: it has a CR or an LF outside a
/// bracketed paste. The terminal brackets a paste only when the line
/// editor turned bracketed paste on, and that editor inserts a pasted line
/// end rather than running the line. A secret never counts, and is not
/// passed here.
pub fn submits(bytes: &[u8]) -> bool {
    const START: &[u8] = b"\x1b[200~";
    const END: &[u8] = b"\x1b[201~";
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    let mut rest = bytes;
    loop {
        let start = find(rest, START);
        let plain = start.map_or(rest, |at| &rest[..at]);
        if plain.iter().any(|byte| matches!(byte, b'\r' | b'\n')) {
            return true;
        }
        let Some(at) = start else {
            return false;
        };
        let pasted = &rest[at + START.len()..];
        // A paste cut off in this write ends with it.
        let Some(end) = find(pasted, END) else {
            return false;
        };
        rest = &pasted[end + END.len()..];
    }
}

/// One observed session's scanners and its end of the evidence queue.
#[derive(Debug)]
pub struct PaneFeed {
    session: SessionId,
    evidence: mpsc::Sender<Observed>,
    state: Mutex<PaneState>,
}

#[derive(Debug)]
struct PaneState {
    marks: MarkScanner,
    switches: ModeScanner,
    reports: OscScanner,
    /// Every mode on, as the output set them.
    modes: Modes,
    /// The modes switched on since the running command started; none at
    /// the prompt.
    fresh: Modes,
    /// No submit or command start since the last prompt return, or since
    /// the session started: a mode switched on now is the shell's own.
    at_prompt: bool,
    /// An item was lost; a resync goes before the next.
    lost: bool,
    /// The latest status report that found no room. It is not evidence
    /// the tracker counts, so losing it owes no resync: it is sent again
    /// once there is room, unless a newer one replaced it.
    held: Option<Observed>,
    found_marks: Vec<ScanEvent>,
    found_switches: Vec<(usize, Switch)>,
}

impl Default for PaneState {
    fn default() -> Self {
        Self {
            marks: MarkScanner::new(),
            switches: ModeScanner::new(),
            reports: OscScanner::new(),
            modes: Modes::default(),
            fresh: Modes::default(),
            at_prompt: true,
            held: None,
            lost: false,
            found_marks: Vec::new(),
            found_switches: Vec::new(),
        }
    }
}

impl PaneFeed {
    /// The view is shown `bytes`. Called on the session's pump.
    pub fn output(&self, bytes: &[u8]) {
        let mut state = self.lock();
        let state = &mut *state;
        // A report held for room goes first: it is older than this chunk.
        self.flush(state);
        state.found_marks.clear();
        state.found_switches.clear();
        let _ = state.marks.scan(bytes, &mut state.found_marks);
        state.switches.scan(bytes, &mut state.found_switches);
        let reports = state.reports.feed(bytes);
        if state.found_marks.is_empty() && state.found_switches.is_empty() && reports.is_empty() {
            return;
        }
        let at = Instant::now();
        let marks = std::mem::take(&mut state.found_marks);
        let switches = std::mem::take(&mut state.found_switches);
        // In output order: a mark and a switch never end at the same byte.
        let mut marks_iter = marks.iter().filter_map(|event| match *event {
            ScanEvent::Mark { mark, end, .. } => Some((end, mark)),
            // The mode scanner is the one that reads modes: it also knows
            // the 47 and 1047 forms, C1 CSI, CAN/SUB and RIS.
            ScanEvent::AltScreen { .. } => None,
        });
        let mut switches_iter = switches.iter().copied();
        let mut next_mark = marks_iter.next();
        let mut next_switch = switches_iter.next();
        loop {
            match (next_mark, next_switch) {
                (Some((mark_end, mark)), Some((switch_end, _))) if mark_end <= switch_end => {
                    self.mark(state, mark, at);
                    next_mark = marks_iter.next();
                }
                (_, Some((_, switch))) => {
                    self.switch(state, switch, at);
                    next_switch = switches_iter.next();
                }
                (Some((_, mark)), None) => {
                    self.mark(state, mark, at);
                    next_mark = marks_iter.next();
                }
                (None, None) => break,
            }
        }
        state.found_marks = marks;
        state.found_switches = switches;
        for signal in reports {
            if let OscSignal::Status(mut report) = signal
                && report.id.is_none()
            {
                // No text is kept.
                report.question = None;
                let item = Observed::Status {
                    session: self.session,
                    report,
                    at,
                };
                self.queue(state, item, at);
            }
        }
    }

    /// The session accepted a write that [`submits`]: typed, sent as bytes
    /// or pasted.
    pub fn submitted(&self) {
        let mut state = self.lock();
        state.at_prompt = false;
        self.send(&mut state, Evidence::Submit, Instant::now());
    }

    fn mark(&self, state: &mut PaneState, mark: Mark, at: Instant) {
        match mark {
            Mark::Output => {
                state.at_prompt = false;
                state.fresh = Modes::default();
                self.send(state, Evidence::CommandStart, at);
            }
            Mark::Done { .. } | Mark::Prompt { secondary: false } => {
                // `D` and the `A` after it are one return.
                if !state.at_prompt {
                    state.at_prompt = true;
                    state.fresh = Modes::default();
                    self.send(state, Evidence::PromptReturn, at);
                }
            }
            Mark::Prompt { secondary: true } | Mark::Input | Mark::Unreadable => {}
        }
    }

    fn switch(&self, state: &mut PaneState, switch: Switch, at: Instant) {
        let turned_on = state.modes.apply(switch);
        if !switch.on {
            state.fresh.apply(switch);
        } else if !state.at_prompt {
            // The first time the running command switches it on.
            if state.fresh.apply(switch) {
                self.send(state, Evidence::ModeEdge { fresh: true }, at);
            }
        } else if turned_on {
            self.send(state, Evidence::ModeEdge { fresh: false }, at);
        }
    }

    fn send(&self, state: &mut PaneState, evidence: Evidence, at: Instant) {
        // The resync stands for the evidence it replaced, this item
        // included: the running command's modes are what it reports.
        let edge = matches!(evidence, Evidence::ModeEdge { .. });
        let item = Observed::Evidence {
            session: self.session,
            evidence,
            at,
        };
        if self.resynced(state, at) && edge {
            return;
        }
        if !state.lost && !self.offer(item) {
            state.lost = true;
        }
    }

    /// A status report: the latest one waits for room, the others are
    /// replaced by it.
    fn queue(&self, state: &mut PaneState, item: Observed, at: Instant) {
        self.resynced(state, at);
        state.held = Some(item);
        self.flush(state);
    }

    /// Sends the held report, after any resync owed, when there is room.
    fn flush(&self, state: &mut PaneState) {
        if state.lost {
            return;
        }
        if let Some(held) = state.held.take()
            && !self.offer(held.clone())
        {
            state.held = Some(held);
        }
    }

    /// Sends the resync a lost item owes, when there is room. Whether it
    /// was sent now; `state.lost` stays set when it could not be.
    fn resynced(&self, state: &mut PaneState, at: Instant) -> bool {
        if state.lost {
            let resync = Observed::Resync {
                session: self.session,
                interactive: state.fresh.any(),
                at,
            };
            if !self.offer(resync) {
                return false;
            }
            state.lost = false;
            return true;
        }
        false
    }

    /// Whether the item was queued, or needs no queue: an observer that is
    /// gone reads nothing.
    fn offer(&self, item: Observed) -> bool {
        match self.evidence.try_send(item) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => true,
            Err(mpsc::error::TrySendError::Full(_)) => false,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PaneState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;

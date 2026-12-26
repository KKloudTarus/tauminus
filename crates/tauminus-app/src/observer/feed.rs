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
//! Each line a write ends outside a bracketed paste is one submit, a CRLF
//! once, up to [`MAX_SUBMITS`] for one write. A prompt return is sent once per return:
//! at the first `D` or primary `A` after a submit or a command start, and
//! not again until the next one, so the `D` and the `A` of one return are
//! one event, with or without `C` ([`Evidence::PromptReturn`] has the
//! contract and its limits). In a shell that never sends `C` the `D` is
//! kept, not dropped: dropping it would count each return no better and
//! would lose every return of a shell that sends `D` without `A`. Counting
//! each primary `A` instead would make a prompt redrawn in place (Ctrl+L,
//! a resize, an asynchronous prompt) a return. What such a shell does not
//! show is a line typed ahead starting: nothing takes the pane off the
//! prompt, so that command's own return is not sent.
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
//! edge for that mode. A resync for lost evidence reports this set, never the
//! shell's own modes.
//!
//! A lost item is made up for by the next item the session has: a pane
//! whose only evidence was lost waits for its next line, mark or switch. A
//! line outdates the modes a resync before it reports, since it may start a
//! program behind the line editor's. Not where the shell's `C` says that a
//! command runs: the line is that command's input, and part of the resync. (A
//! shell started by hand inside the marked one is such a command too.)
//!
//! A session its holder kept (ADR 0053) is painted when the app comes back,
//! or after it missed output. The picture is no new output, but it has the
//! alternate screen and bracketed paste where they are on, and they replace
//! what the feed knew ([`PaneFeed::repaint`]). A picture seldom has marks to
//! say whether the shell is at its prompt. Without any, a mode in it counts as
//! the running command's: a line editor's own binds nothing, because the
//! tracker's reads find the shell in front, and a line typed after the picture
//! outdates it. One typed before the picture is whole may start a program
//! behind the modes it shows, so then they count for nothing. That holds for
//! every line since the last picture: one sent while the connection to the
//! holder was gone reaches the shell only after the picture was taken.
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
use crate::ports::{ConnectionInstance, PaneBinding, ProbeRoot, Repaint, RunGeneration};

/// Evidence items queued for the observer, across every session.
pub const EVIDENCE_QUEUE: usize = 1024;

/// A session's claim and end, for the observer's task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lifecycle {
    /// The observer owns the pane from `generation`. Its session started
    /// `at`, with every interactive mode off, or its holder kept it and a
    /// picture of its modes follows.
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
    /// Evidence for the session was lost to a full queue, or its terminal was
    /// painted anew: drop what the pane gathered and start again.
    /// `interactive` is whether the running command switched a mode on. After
    /// a picture with no marks that may be the shell's own.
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
            picture: Mutex::new(None),
            paste: Mutex::new(Paste::default()),
        }))
    }

    /// A session attached while the feed was set ended.
    pub fn ended(&self, session: SessionId, kind: SessionKind) {
        if kind == SessionKind::Local {
            let _ = self.lifecycle.send(Lifecycle::Ended { session });
        }
    }
}

/// The most [`Evidence::Submit`] one write sends: more lines than this typed
/// ahead in one write are counted as this many.
pub const MAX_SUBMITS: usize = 8;

/// Where the input stands in a bracketed paste, across writes: the
/// terminal brackets a paste only when the line editor turned bracketed
/// paste on, and that editor inserts a pasted line end rather than running
/// the line. A large paste reaches the PTY in several writes.
#[derive(Debug, Default)]
struct Paste {
    /// Inside `ESC [ 200 ~` ... `ESC [ 201 ~`.
    inside: bool,
    /// How much of a bracket the last write ended in.
    matched: usize,
    /// The last byte outside a paste was a CR, so an LF after it, in this
    /// write or the next, ends the same line.
    after_cr: bool,
}

impl Paste {
    /// `ESC [ 2 0`, then `0` or `1`, then `~`.
    const PREFIX: &'static [u8] = b"\x1b[20";

    /// How many lines `bytes` end outside a paste: each CR or LF, with a
    /// CRLF counted once, also across two writes.
    fn submits(&mut self, bytes: &[u8]) -> usize {
        let mut lines = 0;
        for &byte in bytes {
            self.bracket(byte);
            if self.inside {
                self.after_cr = false;
                continue;
            }
            match byte {
                b'\r' => lines += 1,
                b'\n' if !self.after_cr => lines += 1,
                _ => {}
            }
            self.after_cr = byte == b'\r';
        }
        lines
    }

    fn bracket(&mut self, byte: u8) {
        let prefix = Self::PREFIX.len();
        self.matched = match (self.matched, byte) {
            (at, _) if at < prefix && byte == Self::PREFIX[at] => at + 1,
            (at, b'0' | b'1') if at == prefix => {
                // The digit picks the bracket; `~` confirms it below.
                prefix + 1 + usize::from(byte == b'1')
            }
            (at, b'~') if at > prefix => {
                self.inside = at == prefix + 1;
                0
            }
            (_, 0x1b) => 1,
            _ => 0,
        };
    }
}

/// What one scanner found in a batch, before it is merged in output order.
enum Found {
    Mark(Mark),
    Switch(Switch),
    Report(StatusReport),
}

/// What a batch gives the observer, before each kind is collapsed to its
/// last.
enum Pending {
    Evidence(Evidence),
    Report(StatusReport),
}

impl Pending {
    fn same_kind(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Evidence(a), Self::Evidence(b)) => a == b,
            (Self::Report(_), Self::Report(_)) => true,
            _ => false,
        }
    }
}

/// A shell integration mark's evidence, as it moves the pane between its
/// prompt and a command.
fn mark_evidence(state: &mut PaneState, mark: Mark, batch: &mut Vec<Pending>) {
    match mark {
        Mark::Output => {
            state.front = Front::Command;
            state.fresh = Modes::default();
            batch.push(Pending::Evidence(Evidence::CommandStart));
        }
        Mark::Done { .. } | Mark::Prompt { secondary: false } => {
            // `D` and the `A` after it are one return.
            if state.front != Front::Prompt {
                state.front = Front::Prompt;
                state.fresh = Modes::default();
                batch.push(Pending::Evidence(Evidence::PromptReturn));
            }
        }
        Mark::Prompt { secondary: true } | Mark::Input | Mark::Unreadable => {}
    }
}

/// A mode switch's evidence: an edge the running command made fresh, or
/// one at the prompt.
fn switch_evidence(state: &mut PaneState, switch: Switch, batch: &mut Vec<Pending>) {
    let turned_on = state.modes.apply(switch);
    if !switch.on {
        state.fresh.apply(switch);
    } else if state.front != Front::Prompt {
        // The first time the running command switches it on.
        if state.fresh.apply(switch) {
            batch.push(Pending::Evidence(Evidence::ModeEdge { fresh: true }));
        }
    } else if turned_on {
        batch.push(Pending::Evidence(Evidence::ModeEdge { fresh: false }));
    }
}

/// One observed session's scanners and its end of the evidence queue.
#[derive(Debug)]
pub struct PaneFeed {
    session: SessionId,
    evidence: mpsc::Sender<Observed>,
    state: Mutex<PaneState>,
    /// What the picture being painted has shown so far. It takes the place
    /// of `state` once it is whole.
    picture: Mutex<Option<PaneState>>,
    /// Kept apart from `state`: input never waits for an output scan.
    paste: Mutex<Paste>,
}

/// What the output and the input say is in front of the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Front {
    /// The shell: no submit or command start since its last prompt return, or
    /// since the session started. A mode switched on now is the shell's own.
    Prompt,
    /// A line was submitted, or a picture says nothing of the prompt. Without
    /// marks this holds at the later prompts too.
    Unsaid,
    /// A command: the shell said that one started, and not yet that it ended.
    Command,
}

impl Front {
    /// A running command reads a line; at the prompt it may start one.
    fn submitted(&mut self) {
        if *self == Self::Prompt {
            *self = Self::Unsaid;
        }
    }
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
    front: Front,
    /// A line was submitted since the last picture, or since the session
    /// attached.
    typed: bool,
    /// An item was lost; a resync goes before the next.
    lost: bool,
    /// The latest status report that found no room. It is not evidence
    /// the tracker counts, so losing it owes no resync: it is sent again
    /// once there is room, unless a newer one replaced it.
    held: Option<Observed>,
    found_marks: Vec<ScanEvent>,
    found_switches: Vec<(usize, Switch)>,
    found_reports: Vec<(usize, OscSignal)>,
}

impl Default for PaneState {
    fn default() -> Self {
        Self {
            marks: MarkScanner::new(),
            switches: ModeScanner::new(),
            reports: OscScanner::new(),
            modes: Modes::default(),
            fresh: Modes::default(),
            front: Front::Prompt,
            typed: false,
            held: None,
            lost: false,
            found_marks: Vec::new(),
            found_switches: Vec::new(),
            found_reports: Vec::new(),
        }
    }
}

/// The most a scan buffer keeps between batches: a batch dense with
/// escapes may grow one far past what ordinary output needs.
const KEPT_CAPACITY: usize = 256;

impl PaneState {
    /// Moves the state past `bytes` and says what they show, in output
    /// order.
    fn read(&mut self, bytes: &[u8]) -> Vec<Pending> {
        self.found_marks.clear();
        self.found_switches.clear();
        let _ = self.marks.scan(bytes, &mut self.found_marks);
        self.switches.scan(bytes, &mut self.found_switches);
        self.reports.scan(bytes, &mut self.found_reports);
        if self.found_marks.is_empty()
            && self.found_switches.is_empty()
            && self.found_reports.is_empty()
        {
            return Vec::new();
        }
        // In output order: no two of them end at the same byte.
        let mut found: Vec<(usize, Found)> = Vec::new();
        found.extend(self.found_marks.iter().filter_map(|event| match *event {
            ScanEvent::Mark { mark, end, .. } => Some((end, Found::Mark(mark))),
            // The mode scanner is the one that reads modes: it also knows
            // the 47 and 1047 forms, C1 CSI, CAN/SUB and RIS.
            ScanEvent::AltScreen { .. } => None,
        }));
        found.extend(
            self.found_switches
                .iter()
                .map(|&(end, switch)| (end, Found::Switch(switch))),
        );
        found.extend(
            self.found_reports
                .drain(..)
                .filter_map(|(end, signal)| match signal {
                    OscSignal::Status(report) if report.id.is_none() => {
                        Some((end, Found::Report(report)))
                    }
                    _ => None,
                }),
        );
        found.sort_by_key(|&(end, _)| end);
        let mut batch = Vec::new();
        for (_, item) in found {
            match item {
                Found::Mark(mark) => mark_evidence(self, mark, &mut batch),
                Found::Switch(switch) => switch_evidence(self, switch, &mut batch),
                Found::Report(mut report) => {
                    // No text is kept.
                    report.question = None;
                    batch.push(Pending::Report(report));
                }
            }
        }
        self.shrink();
        batch
    }

    fn shrink(&mut self) {
        self.found_marks.clear();
        self.found_switches.clear();
        self.found_reports.clear();
        self.found_marks.shrink_to(KEPT_CAPACITY);
        self.found_switches.shrink_to(KEPT_CAPACITY);
        self.found_reports.shrink_to(KEPT_CAPACITY);
    }
}

impl PaneFeed {
    /// The view is shown `bytes`. Called on the session's pump.
    pub fn output(&self, bytes: &[u8]) {
        let mut state = self.lock();
        let state = &mut *state;
        // A report held for room goes first: it is older than this chunk.
        self.flush(state);
        let batch = state.read(bytes);
        if batch.is_empty() {
            return;
        }
        let at = Instant::now();
        // Of each kind only the last counts: a flood of marks or reports
        // in one batch is one item each, so no pane fills the shared queue.
        let mut kept: Vec<Pending> = Vec::new();
        for item in batch.into_iter().rev() {
            if !kept.iter().any(|k| k.same_kind(&item)) {
                kept.push(item);
            }
        }
        for item in kept.into_iter().rev() {
            match item {
                Pending::Evidence(evidence) => self.send(state, evidence, at),
                Pending::Report(report) => {
                    let item = Observed::Status {
                        session: self.session,
                        report,
                        at,
                    };
                    self.queue(state, item, at);
                }
            }
        }
    }

    /// The session is painted from what its holder has. Nothing in the
    /// picture is evidence of its own, but the modes it ends with are on in
    /// the terminal now, so the observer starts again from them. A picture of
    /// what the session had already changes nothing. Output from before the
    /// picture must have come to [`Self::output`] by its end.
    pub fn repaint(&self, paint: &Repaint) {
        let mut picture = self.picture.lock().unwrap_or_else(PoisonError::into_inner);
        match paint {
            Repaint::Start { .. } => {
                *picture = Some(PaneState {
                    front: Front::Unsaid,
                    ..PaneState::default()
                });
            }
            // Text above the screen.
            Repaint::Rows(_) => {}
            Repaint::Bytes(bytes) => {
                if let Some(picture) = picture.as_mut() {
                    picture.read(bytes);
                }
            }
            Repaint::End { same } => {
                let Some(mut picture) = picture.take().filter(|_| !same) else {
                    return;
                };
                let mut state = self.lock();
                if state.typed {
                    picture.front.submitted();
                    picture.fresh = Modes::default();
                }
                *state = PaneState {
                    lost: true,
                    held: state.held.take(),
                    ..picture
                };
                self.resynced(&mut state, Instant::now());
            }
        }
    }

    /// How many lines input the session is about to write submits: each CR
    /// or LF outside a bracketed paste, a CRLF once ([`Evidence::Submit`]).
    /// A secret is never passed here. Called with the input, before
    /// [`Self::submitted_lines`].
    pub fn submits(&self, bytes: &[u8]) -> usize {
        self.paste
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .submits(bytes)
    }

    /// The session accepted a write that submits `lines` lines: one
    /// [`Evidence::Submit`] each, at most [`MAX_SUBMITS`], so a long paste
    /// without brackets cannot fill the queue. None when a resync is owed and
    /// a marked command reads them: they are part of it.
    pub fn submitted_lines(&self, lines: usize) {
        let mut state = self.lock();
        state.front.submitted();
        state.typed = true;
        let at = Instant::now();
        if state.lost && state.front == Front::Command && state.fresh.any() {
            self.resynced(&mut state, at);
            return;
        }
        for _ in 0..lines.min(MAX_SUBMITS) {
            self.send(&mut state, Evidence::Submit, at);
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
        if let Some(held) = state.held.take() {
            state.held = self.try_offer(held);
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
        self.try_offer(item).is_none()
    }

    /// Queues the item, or gives it back when there is no room.
    fn try_offer(&self, item: Observed) -> Option<Observed> {
        match self.evidence.try_send(item) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => None,
            Err(mpsc::error::TrySendError::Full(item)) => Some(item),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PaneState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;

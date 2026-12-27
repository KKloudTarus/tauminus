// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The session path's side of the producer (issue #1046, ADR 0051): what a
//! local or SSH session tells the observer, and how it gets there without
//! slowing the session.
//!
//! [`Feed`] is set on the [`SessionManager`](crate::SessionManager) once.
//! Each such session claims its pane in the attach path, before its handle
//! reaches the view ([`Feed::attach`]), and gets a [`PaneFeed`] when the
//! observer owns the pane or follows its reports. A local pane with a probe
//! root on a supported backend is owned. An SSH pane, and a local one with
//! no such root (a WSL shell, or macOS), is followed by its reports alone
//! (#1184): of its evidence only the return to the prompt is sent. Telnet,
//! serial and Mosh panes are neither. The session calls the feed with what
//! the view is shown, the
//! same batches the taps hear, and with each write it accepts. It is not a
//! reader of its own and keeps no text: two scanners whose state is a mode
//! and a few bytes find OSC 133 marks ([`MarkScanner`]) and interactive
//! mode switches ([`ModeScanner`]), and a write is only looked at for a
//! line end.
//!
//! OSC 7501 status reports come from the session's one scanner of them
//! ([`PaneStatus`]), and the feed puts them into the session's records in
//! output order with the marks: a return to the prompt, each OSC 133 `D` or
//! primary `A`, ends the reports of the command that ran. No question text
//! is kept. [`Observed::Status`] names the command whose changes wait in the
//! records. The observer drains them once that command's process is found
//! (ADR 0051, #1181). What still waited at a return goes with
//! [`Observed::Cleared`] under the same command number.
//! The feed says whether a batch asked the status query. The session answers it.
//! Notifications and BEL are not evidence of an observed run's activity and
//! go nowhere.
//!
//! What it finds goes out as [`Observed`] items on one bounded queue
//! ([`EVIDENCE_QUEUE`]), with `try_send`: the pump and the writers never
//! wait for the observer. When submits or mode changes are lost, a
//! [`Observed::Resync`] gives the observer the current modes and any
//! pending return to the prompt.
//!
//! The pane keeps any resync, status, clear or prompt it owes.
//! One wake-up per pane sends them as soon as there is room, with no
//! further output and no polling. Claims and session ends go on a
//! queue of their own that is never full: one item at each end of a
//! session, so it holds at most two per session alive. A followed pane's
//! link goes there too: a held session says it once each time its holder is
//! lost or back, never on the word of the program in it.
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
//! edge for that mode. A resync reports this set, never the shell's own
//! modes.
//!
//!
//! The scanning runs on the session's pump, as the outputs tap's does: it
//! reads each byte once, and copying the output to another task would cost
//! more than reading it. Process reads, matching and IPC stay with the
//! observer's task.

use std::collections::VecDeque;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tauminus_domain::interactive_modes::{ModeScanner, Modes, Switch};
use tauminus_domain::osc_status::{OscSignal, StatusChange, StatusReport};
use tauminus_domain::shell_marks::{Mark, MarkScanner, ScanEvent};
use tauminus_domain::{HostRef, SessionId, SessionKind, SessionMeta};
use tokio::runtime::Handle;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use super::engine::Evidence;
use super::{DetectorClaim, ObservationHub, Observations, PaneAttach};
use crate::pane_status::PaneStatus;
use crate::ports::{
    ConnectionInstance, MakeReader, ObserverCapability, OutputTap, PaneBinding, ProbeRoot,
    RunGeneration,
};

/// Evidence items queued for the observer, across every session.
pub const EVIDENCE_QUEUE: usize = 1024;

/// A session's claim and end, for the observer's task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lifecycle {
    /// The observer owns the pane from `generation`. Its session started
    /// `at`, with every interactive mode off.
    Track {
        session: SessionId,
        root: ProbeRoot,
        generation: RunGeneration,
        at: Instant,
        /// The session's OSC 7501 records.
        status: Arc<PaneStatus>,
        /// Its screen, for a reader.
        screen: Arc<ScreenSlot>,
    },
    /// A pane with no process to read: the observer follows its reports from
    /// `generation`.
    Follow {
        session: SessionId,
        generation: RunGeneration,
        /// The session's OSC 7501 records.
        status: Arc<PaneStatus>,
    },
    /// A followed pane's connection was lost, or is back.
    Link {
        session: SessionId,
        up: bool,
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
        /// A prompt also came while the queue was full.
        returned: bool,
        at: Instant,
    },
    /// The session's OSC 7501 records have a change to drain. `painted` when
    /// a holder's picture made it rather than new output.
    Status {
        session: SessionId,
        command: u64,
        painted: bool,
        at: Instant,
    },
    /// What waited in the records when a return to the prompt cleared them.
    Cleared {
        session: SessionId,
        /// The number of the command that ended (`StatusRecords::command`).
        command: u64,
        changes: Vec<StatusChange>,
        at: Instant,
    },
}

/// The observer task's ends of the queues.
#[derive(Debug)]
pub struct FeedQueues {
    pub lifecycle: mpsc::UnboundedReceiver<Lifecycle>,
    pub evidence: mpsc::Receiver<Observed>,
}

/// One observed session's screen, for one reader at a time. The observer asks
/// and stops; the session's pump makes the reader, between two batches of
/// output, so that the reader hears every byte after its checkpoint and none
/// before it. No call waits.
#[derive(Default)]
pub struct ScreenSlot {
    state: Mutex<Slot>,
    /// Wakes the pump to make a reader.
    asked: Notify,
}

#[derive(Default)]
struct Slot {
    /// Counts the requests and stops: a reader made for an older one is not
    /// wanted any more.
    number: u64,
    wanted: Option<MakeReader>,
    reader: Option<Arc<dyn OutputTap>>,
    /// The session ended.
    ended: bool,
}

impl std::fmt::Debug for ScreenSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.lock();
        f.debug_struct("ScreenSlot")
            .field("wanted", &state.wanted.is_some())
            .field("reader", &state.reader.is_some())
            .finish_non_exhaustive()
    }
}

/// One session's slot equals only itself.
impl PartialEq for ScreenSlot {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Eq for ScreenSlot {}

impl ScreenSlot {
    /// Ends the reader before and asks for one that `make` makes.
    pub fn read(&self, make: MakeReader) {
        self.replace(Some(make));
        self.asked.notify_one();
    }

    /// Ends the reader, and one not made yet.
    pub fn stop(&self) {
        self.replace(None);
    }

    /// The session ended: no reader goes on it any more.
    pub(crate) fn end(&self) {
        self.lock().ended = true;
        self.stop();
    }

    fn replace(&self, wanted: Option<MakeReader>) {
        let old = {
            let mut state = self.lock();
            state.number += 1;
            state.wanted = wanted.filter(|_| !state.ended);
            state.reader.take()
        };
        if let Some(old) = old {
            old.end();
        }
    }

    /// Waits until a reader is asked for.
    pub(crate) async fn asked(&self) {
        self.asked.notified().await;
    }

    /// The reader asked for and the request's number.
    pub(crate) fn take_wanted(&self) -> Option<(u64, MakeReader)> {
        let mut state = self.lock();
        let number = state.number;
        state.wanted.take().map(|make| (number, make))
    }

    /// Puts in the reader made for request `number`, or ends it when a later
    /// request or a stop came meanwhile.
    pub(crate) fn install(&self, number: u64, reader: Arc<dyn OutputTap>) {
        let mut state = self.lock();
        if state.number == number && !state.ended {
            state.reader = Some(reader);
        } else {
            drop(state);
            reader.end();
        }
    }

    pub(crate) fn reader(&self) -> Option<Arc<dyn OutputTap>> {
        self.lock().reader.clone()
    }

    fn lock(&self) -> MutexGuard<'_, Slot> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Claims local and SSH panes as they attach and makes their feeds.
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

    /// Claims the pane of a session attaching now: a local or SSH one, since
    /// another transport may not have a terminal program at its other end.
    /// `None` unless the observer owns the pane or follows its reports; a
    /// claimed session is then reported through [`Self::ended`] all the same.
    pub fn attach(
        &self,
        session: SessionId,
        meta: &SessionMeta,
        root: Option<ProbeRoot>,
    ) -> Option<Arc<PaneFeed>> {
        if !matches!(meta.kind, SessionKind::Local | SessionKind::Ssh) {
            return None;
        }
        let host = match meta.saved_host() {
            Some(id) if meta.kind == SessionKind::Ssh => HostRef::Saved(id.clone()),
            _ => HostRef::Local,
        };
        let binding = PaneBinding {
            host,
            instance: ConnectionInstance::LOCAL,
            session,
            pane: None,
        };
        // A root of an SSH stream would be a process of this computer's.
        let root = root.filter(|_| {
            meta.kind == SessionKind::Local
                && self.hub.capability(&HostRef::Local) == ObserverCapability::Supported
        });
        let status = Arc::new(PaneStatus::observed());
        let screen = Arc::<ScreenSlot>::default();
        let track = match root {
            Some(root) => {
                let claim = self.hub.claim(PaneAttach {
                    binding,
                    root: Some(root),
                    managed: meta.agent,
                });
                let DetectorClaim::Observer { generation } = claim else {
                    return None;
                };
                Lifecycle::Track {
                    session,
                    root,
                    generation,
                    at: Instant::now(),
                    status: Arc::clone(&status),
                    screen: Arc::clone(&screen),
                }
            }
            None => Lifecycle::Follow {
                session,
                generation: self.hub.claim_reports(binding, meta.agent)?,
                status: Arc::clone(&status),
            },
        };
        let _ = self.lifecycle.send(track);
        Some(Arc::new(PaneFeed {
            session,
            reports_only: root.is_none(),
            screen,
            status,
            evidence: self.evidence.clone(),
            lifecycle: self.lifecycle.downgrade(),
            runtime: Handle::try_current().ok(),
            state: Arc::default(),
            paste: Mutex::new(Paste::default()),
        }))
    }

    /// A session attached while the feed was set ended.
    pub fn ended(&self, session: SessionId, kind: SessionKind) {
        if matches!(kind, SessionKind::Local | SessionKind::Ssh) {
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

/// What a batch gives, in output order: evidence for the observer, before
/// each kind is collapsed to its last, and reports for the records.
enum Pending {
    Evidence(Evidence),
    Report(StatusReport),
    /// A return to the prompt ends the reports of the command that ran.
    Returned,
}

/// A shell integration mark's evidence, as it moves the pane between its
/// prompt and a command.
fn mark_evidence(state: &mut PaneState, mark: Mark, batch: &mut Vec<Pending>) {
    match mark {
        Mark::Output => {
            state.at_prompt = false;
            state.fresh = Modes::default();
            batch.push(Pending::Evidence(Evidence::CommandStart));
        }
        Mark::Done { .. } | Mark::Prompt { secondary: false } => {
            batch.push(Pending::Returned);
            // `D` and the `A` after it are one return.
            if !state.at_prompt {
                state.at_prompt = true;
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
    } else if !state.at_prompt {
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
    /// No process of the pane is read: its reports are followed.
    reports_only: bool,
    status: Arc<PaneStatus>,
    screen: Arc<ScreenSlot>,
    evidence: mpsc::Sender<Observed>,
    /// Weak: the observer's task ends with the feed, not with the sessions.
    lifecycle: mpsc::WeakUnboundedSender<Lifecycle>,
    /// Writers may run outside the runtime that attached the pane.
    runtime: Option<Handle>,
    /// Shared with the pane's wake-up.
    state: Arc<Mutex<PaneState>>,
    /// Kept apart from `state`: input never waits for an output scan.
    paste: Mutex<Paste>,
}

#[derive(Debug)]
struct PaneState {
    marks: MarkScanner,
    switches: ModeScanner,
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
    /// At most two ended commands, one prompt and one live status.
    owed: VecDeque<Observed>,
    /// The pane's wake-up waits for room.
    waking: bool,
    found_marks: Vec<ScanEvent>,
    found_switches: Vec<(usize, Switch)>,
    found_reports: Vec<(usize, OscSignal)>,
}

impl Default for PaneState {
    fn default() -> Self {
        Self {
            marks: MarkScanner::new(),
            switches: ModeScanner::new(),
            modes: Modes::default(),
            fresh: Modes::default(),
            at_prompt: true,
            owed: VecDeque::new(),
            waking: false,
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
    fn shrink(&mut self) {
        self.found_marks.clear();
        self.found_switches.clear();
        self.found_reports.clear();
        self.found_marks.shrink_to(KEPT_CAPACITY);
        self.found_switches.shrink_to(KEPT_CAPACITY);
        self.found_reports.shrink_to(KEPT_CAPACITY);
    }

    /// A clear takes the place of the status it drained. Keep the first
    /// ended command (the bound run's) and the most recent one.
    fn keep(&mut self, mut notice: Observed) {
        let mut first = true;
        self.owed.retain(|old| match (&mut notice, old) {
            (Observed::Cleared { .. }, Observed::Cleared { .. }) => std::mem::take(&mut first),
            (
                Observed::Status { painted, .. },
                Observed::Status {
                    painted: old_painted,
                    ..
                },
            ) => {
                *painted &= *old_painted;
                false
            }
            (Observed::Cleared { .. }, Observed::Status { .. })
            | (Observed::Evidence { .. }, Observed::Evidence { .. }) => false,
            _ => true,
        });
        self.owed.push_back(notice);
    }

    /// Finish the old command before a resync starts checking the next.
    fn next_owed(&mut self, session: SessionId, now: Instant) -> Option<Observed> {
        if matches!(self.owed.front(), Some(Observed::Cleared { .. })) {
            return self.owed.pop_front();
        }
        if std::mem::take(&mut self.lost) {
            let returned = matches!(
                self.owed.front(),
                Some(Observed::Evidence {
                    evidence: Evidence::PromptReturn,
                    ..
                })
            );
            if returned {
                self.owed.pop_front();
            }
            return Some(Observed::Resync {
                session,
                interactive: self.fresh.any(),
                returned,
                at: now,
            });
        }
        self.owed.pop_front()
    }

    fn owes(&self) -> bool {
        self.lost || !self.owed.is_empty()
    }
}

fn lock(state: &Mutex<PaneState>) -> MutexGuard<'_, PaneState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

impl PaneFeed {
    /// The session's OSC 7501 scanner and records.
    pub fn status(&self) -> &Arc<PaneStatus> {
        &self.status
    }

    /// The session's screen, for the observer's reader.
    pub fn screen(&self) -> &Arc<ScreenSlot> {
        &self.screen
    }

    /// The session's connection was lost (`up` false), or the same session is
    /// reached again. Only a followed pane says so: the observer reads an
    /// owned one.
    pub fn link(&self, up: bool) {
        if !self.reports_only {
            return;
        }
        if let Some(lifecycle) = self.lifecycle.upgrade() {
            let _ = lifecycle.send(Lifecycle::Link {
                session: self.session,
                up,
                at: Instant::now(),
            });
        }
    }

    /// The view is shown `bytes`. Called on the session's pump. Returns
    /// whether they asked the status query.
    pub fn output(&self, bytes: &[u8]) -> bool {
        let mut state = lock(&self.state);
        let state = &mut *state;
        // A notice owed goes first: it is older than this chunk.
        if !state.lost {
            self.flush(state);
        }
        state.found_marks.clear();
        state.found_switches.clear();
        let _ = state.marks.scan(bytes, &mut state.found_marks);
        state.switches.scan(bytes, &mut state.found_switches);
        self.status.scan(bytes, &mut state.found_reports);
        if state.found_marks.is_empty()
            && state.found_switches.is_empty()
            && state.found_reports.is_empty()
        {
            return false;
        }
        let at = Instant::now();
        // In output order: no two of them end at the same byte.
        let mut found: Vec<(usize, Found)> = Vec::new();
        found.extend(state.found_marks.iter().filter_map(|event| match *event {
            ScanEvent::Mark { mark, end, .. } => Some((end, Found::Mark(mark))),
            // The mode scanner is the one that reads modes: it also knows
            // the 47 and 1047 forms, C1 CSI, CAN/SUB and RIS.
            ScanEvent::AltScreen { .. } => None,
        }));
        found.extend(
            state
                .found_switches
                .iter()
                .map(|&(end, switch)| (end, Found::Switch(switch))),
        );
        let mut asked = false;
        found.extend(
            state
                .found_reports
                .drain(..)
                .filter_map(|(end, signal)| match signal {
                    OscSignal::StatusQuery => {
                        asked = true;
                        None
                    }
                    OscSignal::Status(report) => Some((end, Found::Report(report))),
                    OscSignal::Notification(_) | OscSignal::Bell => None,
                }),
        );
        found.sort_by_key(|&(end, _)| end);
        let mut batch = Vec::new();
        for (_, item) in found {
            match item {
                Found::Mark(mark) => mark_evidence(state, mark, &mut batch),
                Found::Switch(switch) => switch_evidence(state, switch, &mut batch),
                Found::Report(mut report) => {
                    // No text is kept.
                    report.question = None;
                    batch.push(Pending::Report(report));
                }
            }
        }
        // Of each kind of evidence only the last counts: a flood of marks in
        // one batch is one item each, and the reports one notice, so no
        // pane fills the shared queue.
        let mut changed = false;
        let mut kept: Vec<Evidence> = Vec::new();
        for item in batch {
            match item {
                Pending::Evidence(evidence) => {
                    kept.retain(|&earlier| earlier != evidence);
                    kept.push(evidence);
                }
                Pending::Report(report) => changed |= self.status.report(report),
                Pending::Returned => {
                    let active = self.clear(state, at);
                    if self.reports_only && active {
                        kept.retain(|&earlier| earlier != Evidence::PromptReturn);
                        kept.push(Evidence::PromptReturn);
                    }
                    changed = false;
                }
            }
        }
        for evidence in kept {
            self.send(state, evidence, at);
        }
        // A followed pane has one notice on its way at most, so a flood of
        // its reports leaves the queue to the others.
        if changed && !(self.reports_only && self.status.noticed.swap(true, Ordering::AcqRel)) {
            self.status_notice(state, false, at);
        }
        state.shrink();
        asked
    }

    /// The command ended, and its records go. A run of that command still
    /// hears what waited, such as its `done`; with no such run it is lost.
    /// Returns whether the records named a program before clearing.
    fn clear(&self, state: &mut PaneState, at: Instant) -> bool {
        let (named, command, changes) = {
            let mut records = self.status.records();
            let named = records.app().is_some();
            let command = records.command();
            (named, command, records.end_command())
        };
        // What the next command reports gets a notice behind this return.
        self.status.noticed.store(false, Ordering::Release);
        if !changes.is_empty() {
            let item = Observed::Cleared {
                session: self.session,
                command,
                changes,
                at,
            };
            self.owe(state, item);
        }
        named
    }

    /// The session's records changed by other than its output: its holder
    /// painted them. Called on the session's pump.
    pub fn reported(&self) {
        self.status_notice(&mut lock(&self.state), true, Instant::now());
    }

    fn status_notice(&self, state: &mut PaneState, painted: bool, at: Instant) {
        let item = Observed::Status {
            session: self.session,
            command: self.status.records().command(),
            painted,
            at,
        };
        self.owe(state, item);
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
    /// without brackets cannot fill the queue.
    pub fn submitted_lines(&self, lines: usize) {
        let mut state = lock(&self.state);
        state.at_prompt = false;
        let at = Instant::now();
        for _ in 0..lines.min(MAX_SUBMITS) {
            self.send(&mut state, Evidence::Submit, at);
        }
    }

    fn send(&self, state: &mut PaneState, evidence: Evidence, at: Instant) {
        // With no process to read, only the return to the prompt matters.
        if self.reports_only && evidence != Evidence::PromptReturn {
            return;
        }
        // The resync stands for the evidence it replaced, this item
        // included: the running command's modes are what it reports.
        let edge = matches!(evidence, Evidence::ModeEdge { .. });
        let item = Observed::Evidence {
            session: self.session,
            evidence,
            at,
        };
        if evidence == Evidence::PromptReturn {
            self.owe(state, item);
            return;
        }
        let lost = state.lost;
        self.flush(state);
        if state.lost || (lost && edge) {
            return;
        }
        if !state.owed.is_empty()
            || matches!(
                self.evidence.try_send(item),
                Err(mpsc::error::TrySendError::Full(_))
            )
        {
            state.lost = true;
            self.wake(state);
        }
    }

    fn owe(&self, state: &mut PaneState, item: Observed) {
        state.keep(item);
        self.flush(state);
    }

    /// Reserve first, so the pump and the wake-up take the same next item.
    fn flush(&self, state: &mut PaneState) {
        while state.owes() {
            match self.evidence.try_reserve() {
                Ok(room) => {
                    if let Some(item) = state.next_owed(self.session, Instant::now()) {
                        room.send(item);
                    }
                }
                Err(mpsc::error::TrySendError::Closed(())) => {
                    state.owed.clear();
                    state.lost = false;
                }
                Err(mpsc::error::TrySendError::Full(())) => {
                    self.wake(state);
                    return;
                }
            }
        }
    }

    /// One task per backed-up pane waits for capacity without holding the lock.
    fn wake(&self, state: &mut PaneState) {
        if state.waking {
            return;
        }
        let Some(runtime) = self.runtime.clone().or_else(|| Handle::try_current().ok()) else {
            return;
        };
        state.waking = true;
        let (queue, shared) = (self.evidence.clone(), Arc::clone(&self.state));
        let session = self.session;
        runtime.spawn(async move {
            // A gone observer reads nothing.
            while let Ok(room) = queue.reserve().await {
                let mut state = lock(&shared);
                if let Some(item) = state.next_owed(session, Instant::now()) {
                    room.send(item);
                }
                if !state.owes() {
                    state.waking = false;
                    return;
                }
            }
        });
    }
}

#[cfg(test)]
mod tests;

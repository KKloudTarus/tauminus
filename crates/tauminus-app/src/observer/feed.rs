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
//! mode switches ([`ModeScanner`]). Writes are scanned for line ends and Ctrl+Z.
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
//! wait for the observer. What finds no room there goes beside the queue, in
//! [`Updates`], and wakes the observer, so nothing depends on the pane having
//! more to say. Lost evidence becomes a [`Observed::Resync`], which tells the
//! observer to drop the pane's evidence, also what is still queued, and to
//! start again from the modes the output set, so no window opens on half the
//! evidence. It also says when the shell last came back to its prompt: a run
//! that no read has found since may have been stopped there. A pane has there
//! at most one resync and one status notice, the latest, and a bounded list of
//! what ended commands left in its records.
//! Claims and session ends go on a queue of their own that is never
//! full: one item at each end of a session, so it holds at most two per session
//! alive. A followed pane's link goes there too: a held session says it once
//! each time its holder is lost or back, never on the word of the program in it.
//!
//! A followed pane takes no room in the evidence queue: all it says waits beside
//! it and is taken together. So what its ended commands left goes first, then
//! its latest return to the prompt, then the notice of what came since, and a
//! flood of its reports leaves the queue to the others.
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
//! A line outdates the modes that were on before it, since it may start a
//! program behind the line editor's: the resync for a lost line counts none of
//! them. Not where the shell's `C` says that a command runs: the line is that
//! command's input, and part of the resync. (A shell started by hand inside the
//! marked one is such a command too.)
//!
//! A session its holder kept (ADR 0053) is painted when the app comes back,
//! or after it missed output. The picture is no new output, but it has the
//! alternate screen and bracketed paste where they are on, and they replace
//! what the feed knew ([`PaneFeed::repaint`]). That is a resync too, and never
//! needs room in the queue. A picture seldom has marks to say whether the shell
//! is at its prompt. Without any, a mode in it counts as the running command's:
//! a line editor's own binds nothing, because the tracker's reads find the
//! shell in front, and a line typed after the picture outdates it. One typed
//! before the picture is whole may start a program behind the modes it shows,
//! so then they count for nothing. That holds for every line since the last
//! picture: one sent while the connection to the holder was gone reaches the
//! shell only after the picture was taken.
//!
//! The scanning runs on the session's pump, as the outputs tap's does: it
//! reads each byte once, and copying the output to another task would cost
//! more than reading it. Process reads, matching and IPC stay with the
//! observer's task.

use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, Weak};

use tauminus_domain::interactive_modes::{ModeScanner, Modes, Switch};
use tauminus_domain::osc_status::{MAX_CHANGES, OscSignal, StatusChange, StatusReport};
use tauminus_domain::shell_marks::{Mark, MarkScanner, ScanEvent};
use tauminus_domain::{HostRef, SessionId, SessionKind, SessionMeta};
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;

use super::engine::Evidence;
use super::{DetectorClaim, ObservationHub, Observations, PaneAttach};
use crate::pane_status::{Arrivals, PaneStatus};
use crate::ports::{
    ConnectionInstance, MakeReader, ObserverCapability, OutputTap, PaneBinding, ProbeRoot, Repaint,
    RunGeneration, ScreenModel,
};

/// Evidence items queued for the observer, across every session.
pub const EVIDENCE_QUEUE: usize = 1024;

/// A session's claim and end, for the observer's task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Lifecycle {
    /// The observer owns the pane from `generation`. Its session started
    /// `at`, with every interactive mode off, or its holder kept it and a
    /// picture of its modes follows.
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

/// What a session's output or input showed, for the observer's task. `number`
/// is the place among the session's items: what comes beside the queue may be
/// newer than some that are still in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    Evidence {
        session: SessionId,
        number: u64,
        evidence: Evidence,
        at: Instant,
    },
    /// Evidence for the session was lost to a full queue, or its terminal was
    /// painted anew: drop what the pane gathered, with all older evidence, and
    /// start again. `interactive` is whether the running command switched a
    /// mode on. After a picture with no marks that may be the shell's own.
    /// `prompted` is when the output last showed the shell back at its prompt,
    /// which the evidence it stands for may not have said yet.
    Resync {
        session: SessionId,
        number: u64,
        interactive: bool,
        prompted: Option<Instant>,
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
        arrivals: Arrivals,
        at: Instant,
    },
}

/// What waits for the observer beside the queue, which may be full: the panes
/// that have an [`Update`].
#[derive(Debug, Default)]
pub struct Updates {
    pub(super) model: OnceLock<Weak<dyn ScreenModel>>,
    waiting: Mutex<Vec<Arc<Mutex<Update>>>>,
    come: Notify,
}

/// What one pane has beside the queue.
#[derive(Debug, Default)]
pub struct Update {
    /// The latest resync. It stands for all older evidence, also what is still
    /// queued. Of a followed pane, its latest return to the prompt.
    pub resync: Option<Observed>,
    /// The latest [`Observed::Status`].
    pub report: Option<Observed>,
    /// At most [`MAX_CHANGES`] ended commands per pane. On overflow the first
    /// (which may have a bound run) stays and the latest replaces the last.
    pub cleared: Vec<Observed>,
}

impl Updates {
    /// Returns once something waits.
    pub async fn come(&self) {
        self.come.notified().await;
    }

    /// Everything that waits.
    pub fn take(&self) -> Vec<Update> {
        let waiting = std::mem::take(&mut *locked(&self.waiting));
        waiting
            .into_iter()
            .map(|pane| std::mem::take(&mut *locked(&pane)))
            .collect()
    }

    /// A notice is `painted` only if the one it replaces was too.
    /// Announce each waiting pane once so floods in other panes cannot delay it.
    fn put(&self, pane: &Arc<Mutex<Update>>, mut item: Observed) {
        let mut update = locked(pane);
        let waits =
            update.resync.is_some() || update.report.is_some() || !update.cleared.is_empty();
        match item {
            Observed::Status {
                session,
                command,
                painted,
                at,
            } => {
                let new = matches!(update.report, Some(Observed::Status { painted: false, .. }));
                update.report = Some(Observed::Status {
                    session,
                    command,
                    painted: painted && !new,
                    at,
                });
            }
            Observed::Cleared {
                ref mut changes, ..
            } => {
                // The changes the notice told of went with the clear.
                update.report = None;
                if update.cleared.len() == MAX_CHANGES {
                    update.cleared.pop();
                    changes.insert(0, StatusChange::Gap);
                }
                update.cleared.push(item);
            }
            Observed::Evidence { .. } | Observed::Resync { .. } => update.resync = Some(item),
        }
        drop(update);
        if !waits {
            locked(&self.waiting).push(Arc::clone(pane));
            self.come.notify_one();
        }
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The observer task's ends of the queues.
#[derive(Debug)]
pub struct FeedQueues {
    pub lifecycle: mpsc::UnboundedReceiver<Lifecycle>,
    pub evidence: mpsc::Receiver<Observed>,
    pub updates: Arc<Updates>,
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
    updates: Arc<Updates>,
}

impl Feed {
    pub fn new(hub: Arc<ObservationHub>) -> (Self, FeedQueues) {
        Self::with_capacity(hub, EVIDENCE_QUEUE)
    }

    pub fn with_capacity(hub: Arc<ObservationHub>, capacity: usize) -> (Self, FeedQueues) {
        let (lifecycle, lifecycle_rx) = mpsc::unbounded_channel();
        let (evidence, evidence_rx) = mpsc::channel(capacity);
        let updates = Arc::new(Updates::default());
        (
            Self {
                hub,
                lifecycle,
                evidence,
                updates: Arc::clone(&updates),
            },
            FeedQueues {
                lifecycle: lifecycle_rx,
                evidence: evidence_rx,
                updates,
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
        let status = Arc::new(PaneStatus::observed(root.is_none()));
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
            updates: Arc::clone(&self.updates),
            update: Arc::default(),
            state: Mutex::new(PaneState::default()),
            picture: Mutex::new(None),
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
    /// Ctrl+Z outside a paste in the latest write.
    suspend: bool,
}

impl Paste {
    /// `ESC [ 2 0`, then `0` or `1`, then `~`.
    const PREFIX: &'static [u8] = b"\x1b[20";

    /// How many lines `bytes` end outside a paste: each CR or LF, with a
    /// CRLF counted once, also across two writes.
    fn submits(&mut self, bytes: &[u8]) -> usize {
        let mut lines = 0;
        self.suspend = false;
        for &byte in bytes {
            self.bracket(byte);
            if self.inside {
                self.after_cr = false;
                continue;
            }
            match byte {
                0x1a => self.suspend = true,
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
            state.front = Front::Command;
            state.fresh = Modes::default();
            batch.push(Pending::Evidence(Evidence::CommandStart));
        }
        Mark::Done { .. } | Mark::Prompt { secondary: false } => {
            batch.push(Pending::Returned);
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
    /// No process of the pane is read: its reports are followed.
    reports_only: bool,
    status: Arc<PaneStatus>,
    screen: Arc<ScreenSlot>,
    evidence: mpsc::Sender<Observed>,
    /// Weak: the observer's task ends with the feed, not with the sessions.
    lifecycle: mpsc::WeakUnboundedSender<Lifecycle>,
    updates: Arc<Updates>,
    /// What this pane has in `updates`.
    update: Arc<Mutex<Update>>,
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
    /// Every mode on, as the output set them.
    modes: Modes,
    /// The modes switched on since the running command started; none at
    /// the prompt.
    fresh: Modes,
    front: Front,
    /// When the output last brought the shell back to its prompt. A picture
    /// does not say when, so it changes nothing here.
    prompted: Option<Instant>,
    /// A line was submitted since the last picture, or since the session
    /// attached.
    typed: bool,
    /// How many items the session has had.
    items: u64,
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
            front: Front::Prompt,
            prompted: None,
            typed: false,
            items: 0,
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
    /// The next item's place among the session's.
    fn number(&mut self) -> u64 {
        self.items += 1;
        self.items
    }

    /// Moves the state past `bytes` and says what they show, in output order,
    /// and whether they asked the status query. Without `status`, as for a
    /// picture, whose reports the records read apart, no report is looked for.
    fn read(&mut self, bytes: &[u8], status: Option<&PaneStatus>) -> (Vec<Pending>, bool) {
        self.found_marks.clear();
        self.found_switches.clear();
        let _ = self.marks.scan(bytes, &mut self.found_marks);
        self.switches.scan(bytes, &mut self.found_switches);
        if let Some(status) = status {
            status.scan(bytes, &mut self.found_reports);
        }
        if self.found_marks.is_empty()
            && self.found_switches.is_empty()
            && self.found_reports.is_empty()
        {
            return (Vec::new(), false);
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
        let mut asked = false;
        found.extend(
            self.found_reports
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
                Found::Mark(mark) => mark_evidence(self, mark, &mut batch),
                Found::Switch(switch) => switch_evidence(self, switch, &mut batch),
                Found::Report(mut report) => {
                    // No text is kept.
                    report.question = report.question.as_ref().map(crate::pane_status::unread);
                    batch.push(Pending::Report(report));
                }
            }
        }
        self.shrink();
        (batch, asked)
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
    pub(crate) fn restored_picture(&self, picture: &crate::session::ScreenSnapshot) {
        if !self.reports_only
            && self.status.restored()
            && let Some(model) = self.updates.model.get().and_then(Weak::upgrade)
            && let Some(hash) = model.screen_hash(picture.size, picture.contents.as_bytes())
        {
            self.status.set_restored_text(hash);
        }
    }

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
        let mut state = self.lock();
        let state = &mut *state;
        let (batch, asked) = state.read(bytes, Some(&self.status));
        if batch.is_empty() {
            return asked;
        }
        let at = Instant::now();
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
                    let active = self.clear(at);
                    if self.reports_only && active {
                        kept.retain(|&earlier| earlier != Evidence::PromptReturn);
                        kept.push(Evidence::PromptReturn);
                    }
                    changed = false;
                }
            }
        }
        if kept.contains(&Evidence::PromptReturn) {
            state.prompted = Some(at);
        }
        for evidence in kept {
            // The state is past the whole batch: a resync stands for the rest
            // of it too.
            if !self.send(state, evidence, at) {
                self.resync(state, at);
                break;
            }
        }
        if changed {
            self.status_notice(false, at);
        }
        asked
    }

    /// The command ended, and its records go. A run of that command still
    /// hears what waited, such as its `done`; with no such run it is lost.
    /// Returns whether the records named a program before clearing.
    fn clear(&self, at: Instant) -> bool {
        let (named, command, changes, arrivals) = {
            let mut records = self.status.records();
            let named = records.app().is_some();
            let command = records.command();
            let arrivals = self.status.take_arrivals();
            (named, command, records.end_command(), arrivals)
        };
        if !changes.is_empty() {
            let item = Observed::Cleared {
                session: self.session,
                command,
                changes,
                arrivals,
                at,
            };
            if let Some(item) = self.offer(item) {
                self.updates.put(&self.update, item);
            }
        }
        named
    }

    /// The session's records changed by other than its output: its holder
    /// painted them. Called on the session's pump.
    pub fn reported(&self) {
        self.status_notice(true, Instant::now());
    }

    /// The records have a change. It is not evidence the tracker counts, so a
    /// notice that finds no room needs no resync: the records keep the changes,
    /// and one notice waits, room or not, until the observer takes it.
    fn status_notice(&self, painted: bool, at: Instant) {
        let item = Observed::Status {
            session: self.session,
            command: self.status.records().command(),
            painted,
            at,
        };
        let waits = locked(&self.update).report.is_some();
        let left = if waits { Some(item) } else { self.offer(item) };
        if let Some(item) = left {
            self.updates.put(&self.update, item);
        }
    }

    /// The session is painted from what its holder has. Nothing in the
    /// picture is evidence of its own, but the modes it ends with are on in
    /// the terminal now, so the observer starts again from them. A picture of
    /// what the session had already changes nothing. Output from before the
    /// picture must have come to [`Self::output`] by its end.
    pub fn repaint(&self, paint: &Repaint) {
        // A followed pane has no modes to read: its records, read apart, say
        // what the picture holds.
        if self.reports_only {
            return;
        }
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
                    picture.read(bytes, None);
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
                    items: state.items,
                    prompted: state.prompted,
                    ..picture
                };
                self.resync(&mut state, Instant::now());
            }
        }
    }

    /// Lines submitted and a possible suspension outside a paste. No secrets reach here.
    pub(crate) fn scan_input(&self, bytes: &[u8]) -> (usize, bool) {
        let mut paste = locked(&self.paste);
        let lines = paste.submits(bytes);
        (lines, paste.suspend)
    }

    pub(crate) fn accepted_input(&self, lines: usize, suspend: bool) {
        if suspend && !self.reports_only {
            let mut state = self.lock();
            let at = Instant::now();
            state.prompted = Some(at);
            if !self.send(&mut state, Evidence::Suspend, at) {
                self.resync(&mut state, at);
            }
        }
        if lines > 0 {
            self.submitted_lines(lines);
        }
    }

    /// The session accepted a write that submits `lines` lines: one
    /// [`Evidence::Submit`] each, at most [`MAX_SUBMITS`], so a long paste
    /// without brackets cannot fill the queue. None while a resync waits and a
    /// marked command reads them: they are part of it.
    pub fn submitted_lines(&self, lines: usize) {
        let mut state = self.lock();
        let state = &mut *state;
        self.status.take_screen_restore();
        state.front.submitted();
        state.typed = true;
        // With no process to read, a line is no evidence.
        if self.reports_only {
            return;
        }
        let at = Instant::now();
        let input = state.front == Front::Command;
        if input && state.fresh.any() && locked(&self.update).resync.is_some() {
            self.resync(state, at);
            return;
        }
        for _ in 0..lines.min(MAX_SUBMITS) {
            if !self.send(state, Evidence::Submit, at) {
                if !input {
                    // It may have started a program, whose modes these are not.
                    state.fresh = Modes::default();
                }
                self.resync(state, at);
                return;
            }
        }
    }

    /// Whether the evidence was queued. When not, a resync has to stand for it.
    fn send(&self, state: &mut PaneState, evidence: Evidence, at: Instant) -> bool {
        let item = Observed::Evidence {
            session: self.session,
            number: state.number(),
            evidence,
            at,
        };
        if self.reports_only {
            // With no process to read, only the return to the prompt matters.
            if evidence == Evidence::PromptReturn
                && let Some(item) = self.offer(item)
            {
                self.updates.put(&self.update, item);
            }
            return true;
        }
        self.offer(item).is_none()
    }

    /// The observer starts again from the running command's modes, whether the
    /// queue has room or not.
    fn resync(&self, state: &mut PaneState, at: Instant) {
        let resync = Observed::Resync {
            session: self.session,
            number: state.number(),
            interactive: state.fresh.any(),
            prompted: state.prompted,
            at,
        };
        if !self.evidence.is_closed() {
            self.updates.put(&self.update, resync);
        }
    }

    /// Queues the item, or gives it back to wait beside the queue: when there
    /// is no room, and always for a followed pane, so that its items keep their
    /// order. An observer that is gone reads nothing and needs none.
    fn offer(&self, item: Observed) -> Option<Observed> {
        if self.reports_only {
            return (!self.evidence.is_closed()).then_some(item);
        }
        match self.evidence.try_send(item) {
            Ok(()) | Err(mpsc::error::TrySendError::Closed(_)) => None,
            Err(mpsc::error::TrySendError::Full(item)) => Some(item),
        }
    }

    fn lock(&self) -> MutexGuard<'_, PaneState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests;

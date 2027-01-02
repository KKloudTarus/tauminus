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
//! [`ObservationHub::batch`](super::ObservationHub::batch). Exit waits are the caller's too: the tracker
//! says when to register or drop one ([`Action`]) and takes their
//! outcomes through [`exited`](RunTracker::exited) and
//! [`watch_failed`](RunTracker::watch_failed).
//!
//! # Reads
//!
//! Evidence opens a window of probes at [`PROBES_MS`] after it. A window
//! still planning probes is kept: an Enter in a TUI, or a burst of them,
//! never restarts it. With no fresh run, the latest submit or command
//! start made during the window is remembered, and a prompt return moves
//! it to its own time. An attach state is remembered too, also with a fresh
//! run, and discards the read in flight, which may have found the program
//! from before. The pane also counts the lines entered with no
//! fresh run whose command has not returned: a prompt return with lines
//! still waiting starts the next one at that time, even when its own Enter
//! opened the window that is planning, and a command start with none
//! waiting is a new command. A window that closes clears the count only
//! when the latest prompt return came after the latest submit or command
//! start, and no read since that return found a process: the shell is idle
//! at its prompt. A remembered command always gets a window from its
//! time: when the window's last planned probe leaves, skipping probes
//! already past, or at the latest once nothing more is due, with one read
//! now for the probes already past. A pane with a fresh run never opens a
//! window for a submit: it makes one check read [`CHECK_MS`] later, at
//! most once per [`CHECK_SPACING_MS`], so a read failure, a stopped job or
//! a missed exit shows at the next Enter without polling the TUI. A fresh
//! mode edge asks for a read within [`MODE_EDGE_MS`]. Reads due within
//! [`COALESCE_MS`] of each other leave together, one process list for the
//! batch. The first idle read is inconclusive; the window stops at a bound
//! run, a verified prompt return, or its last probe. A prompt return that
//! came after the read of a bound run left counts as one after that read,
//! which may have looked before the agent was stopped. Nothing reads an idle
//! shell outside a window, except a pane with a badge: it has no exit
//! wait, so it is read again every [`BADGE_RECHECK_MS`], on a grid all such
//! panes share, until a read takes the badge away or a read fails.
//!
//! Each pane has a read budget, so no stream of evidence reads without a
//! limit. A boundary on a fresh run, and any evidence for a run whose exit
//! wait is missing, open at most one window per [`CHECK_SPACING_MS`]; an
//! early one keeps its own time but its reads wait for the spacing. At most
//! [`EDGE_READS`] mode edges per [`CHECK_SPACING_MS`] get their own read;
//! later ones share one read when the spacing passes. After a window's last
//! planned probe, one more confirmation is allowed until new evidence.
//!
//! # Binding
//!
//! A run binds when the same verified identity is read twice, the second
//! read issued at least [`MIN_APART_MS`] after the first was applied (a
//! confirming read [`CONFIRM_MS`] after the first sample, when the window
//! has none), and the run has interactive evidence of its own: a fresh
//! mode edge after the evidence that opened the window, or, on attach,
//! the PTY's trusted mode state. A status record that names the product
//! read is such evidence too, and its arrival starts a check, so no mode
//! need change first (see Status reports); the two reads are needed all
//! the same. Mode evidence ends at a prompt return, at an idle read that
//! follows a read of a process (a shell without marks), or when a window
//! closes with no command waiting. A submit or a window restart discards
//! nothing. A new identity, at its first sample, keeps only evidence that
//! came after the latest submit or command start, also within one
//! millisecond; an Enter after that sample changes nothing. A read only
//! clears evidence that came before it was issued. Modes the shell
//! inherited count for nothing.
//!
//! Without marks some sequences look alike, and the tracker then binds
//! nothing until a fresh mode edge: an Enter between a CLI's evidence and
//! its first sample, and an edge the next CLI made before an idle read that
//! followed an earlier command's read. In the other direction, one line
//! that runs two commands (`vim; claude -p`) gives the second the first's
//! edges, and trusted attach state with no command since then goes to the
//! next CLI read: each looks like a wrapper read before its own CLI. A
//! late exit notification also drops evidence the next CLI showed before
//! it, because an exit, unlike a verified prompt return, has no issue time.
//!
//! Counting lines has these accepted limits. Two come from a shell
//! without `C` marks:
//!
//! - A silent command typed ahead, such as `wait`, can read as idle for its
//!   whole window, and that window's close clears the count. If the window
//!   of a line typed after it is still planning when it returns, a CLI that
//!   starts slowly from that line stays hidden until a fresh mode edge.
//! - A line entered before attach or rebind was never counted, so a prompt
//!   return inside the attach or reconnect window starts no new window for
//!   it.
//!
//! In any shell, an Enter read by a pager looks like a line typed ahead,
//! and costs at most one extra window at a prompt return; so does each
//! line of an unbracketed paste a program reads rather than the shell. More
//! lines than `feed::MAX_SUBMITS` in one write count as that many, and lines
//! typed before evidence was lost as one at most.
//!
//! # Status reports
//!
//! The pane's OSC 7501 records live with its session ([`PaneStatus`]). A
//! change in them for a pane with no bound run opens a window, as a mode
//! edge does, and the changes wait there. A record that names the product a
//! read found in front counts as interactive evidence for it, so a CLI that
//! asks before it turns any mode on, such as at a trust question, is found.
//! Binding applies the waiting changes in the same batch, and no report ever
//! makes a row without a confirmed process. The reports go when the prompt
//! returns (the feed), or the process exits or another replaces it before its
//! command ended. A read that finds nothing in front, or another process in
//! the run's place, drops the ones that came before it was issued, and only
//! those: their program is gone, and what came since is the next one's.
//!
//! While a run is bound, a holder's picture and another product's reports are
//! also kept aside, and nothing shows the latter. A read that finds the run
//! still in front drops them; once its process is gone they are the pane's
//! records, for the next run of that product.
//!
//! Each return to the prompt ends a command, and a run takes the changes of
//! its own command only: the one the records held when the read that found it
//! was issued. Later reports wait in the records until a read finds the
//! run's process still in front, or confirms the next one.
//!
//! # Generations and failures
//!
//! Each read carries the generation it was issued under. A read, an exit or
//! a watch failure from an older one changes nothing. A failed or
//! unavailable read marks the run stale and retries at [`RETRIES_MS`], then
//! waits for fresh evidence. An exit wait that could not be registered does
//! the same on a counter of its own, and every read that does not end the
//! run asks for the wait again. A read of another process in front of a
//! stale run goes on with the same retries. In front of a fresh one it is
//! taken for the run's own tool, unless the shell came back to its prompt
//! since a read found the run: then the run is stale. Disconnect and
//! suspension, a stopped job included (#1086), are never an exit. A stopped
//! job read at the prompt counts as a return to it, also in a shell that
//! sends no marks. A dropped link marks the run stale and stops reading until
//! [`rebind`](RunTracker::rebind).
//!
//! # Panes known by their reports alone
//!
//! A pane with no process to read (#1184) is followed, not tracked: nothing
//! above applies to it, so it has no read, exit wait or screen. Its reports
//! go to the hub as they are drained. A `clear` makes its run Unknown, and
//! [`CLEAR_ENDS_MS`] later the run ends unless a report came meanwhile. That
//! clock has a timer of its own, which no read holds back. A return to the
//! prompt ends the run at once. While the pane's connection is down its run
//! is stale and the clock stands still.
//!
//! [`ForegroundProbe::read`]: crate::ports::ForegroundProbe::read

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use tauminus_domain::SessionId;
use tauminus_domain::agent_status::Stamp;
use tauminus_domain::osc_status::StatusChange;

use super::{Batch, Rebound, Rejected, RunStatus};
use crate::pane_status::{Arrivals, PaneStatus};
use crate::ports::{
    Candidate, CliId, ExitWatchError, ForegroundRead, ProbeRoot, ProcessIdentity, RunGeneration,
    Unavailable,
};

/// How often a pane with a badge is read again, in milliseconds.
pub const BADGE_RECHECK_MS: u64 = 2000;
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
/// The least time between two submits that each make a check read, and
/// the period of a pane's read budget.
pub const CHECK_SPACING_MS: u64 = 2000;
/// Mode edges per [`CHECK_SPACING_MS`] that each get their own read.
pub const EDGE_READS: usize = 3;
/// How long after a `clear` a run known by its reports alone ends. Claude
/// Code sends `clear` after its trust question and `idle` 1.6 s later.
pub const CLEAR_ENDS_MS: u64 = 3000;
/// How long after a `clear` the screen of a run found by its process stays
/// unread. Claude Code sends one on its way out and takes its own screen away:
/// a question answered before it would show as open until the exit is heard.
/// The installed app heard it within 0.6 s, and an open question may take 2 s.
pub const CLEAR_READ_MS: u64 = 1000;

/// A pane with no process to read: its reports are all there is.
#[derive(Debug)]
struct Followed {
    generation: RunGeneration,
    /// The feed keeps only the latest prompt return between drains.
    command: Option<u64>,
    /// The session's OSC 7501 records.
    status: Arc<PaneStatus>,
    /// When the run that said `clear` ends, while the link is up.
    ends: Option<u64>,
    /// When the link dropped.
    down: Option<u64>,
}

impl Followed {
    fn due(&self, at: u64) -> bool {
        self.down.is_none() && self.ends.is_some_and(|end| end <= at)
    }
}

/// What the session path saw. The time comes with the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    /// A session attached to the pane. `interactive` is the PTY's trusted
    /// mode state: the shell is in an interactive program's modes now.
    Attach { interactive: bool },
    /// A dropped connection's session was rebound to the pane.
    Reconnect,
    /// The shell accepted a line: CR or LF, typed bytes or a paste.
    ///
    /// Send one per line the session accepts, as the feed does: each CR or
    /// LF outside a bracketed paste, with a CRLF counted once even across
    /// two writes, so an unbracketed paste of three lines is three submits.
    /// One write sends at most `feed::MAX_SUBMITS`; more lines than that
    /// typed ahead at once count as that many. A bracketed paste submits
    /// nothing, since the line editor inserts its lines rather than running
    /// them; the Enter after it does. The feed leaves out lines that a resync
    /// stands for.
    Submit,
    /// Ctrl+Z may have stopped the foreground job without a shell mark.
    Suspend,
    /// The shell returned to its prompt: OSC 133 `D`, or a primary `A`.
    /// The command that ran has ended.
    ///
    /// Send one per return: each takes one line off the count. The feed
    /// sends it at the first `D` or primary `A` after a submit or a command
    /// start and none until the next, so a shell that sends both counts
    /// each return once, with or without `C`. It can still be off by one:
    /// a submit that lands between a `D` and its `A` makes two events of
    /// one return, and returns that land in one output batch make one.
    /// Without `C`, nothing takes the feed off the prompt when a line typed
    /// ahead runs, so that command's own return is not sent. A count left
    /// too high costs an extra window at a prompt return until a window
    /// closes at an idle prompt. In a shell that sends `C`, one left too
    /// low is made up by the next `C`, which then counts as a new command.
    PromptReturn,
    /// A command started: OSC 133 `C`.
    CommandStart,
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
    /// The number of the pane's last status report then.
    reports: u64,
    /// The command whose reports the records held then.
    command: u64,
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

/// When evidence came, and its place among all that came: of two items in one
/// millisecond, one was still the first. Ordered as they came.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Moment {
    at: u64,
    order: u64,
}

#[derive(Debug)]
struct Pane {
    root: ProbeRoot,
    /// The session's OSC 7501 records.
    status: Option<Arc<PaneStatus>>,
    generation: RunGeneration,
    /// The product recognized in front with no interactive evidence: the
    /// pane shows its badge, not a run, until a read finds it gone or its
    /// run is found.
    badge: Option<CliId>,
    /// When reads fall due, earliest first.
    due: Vec<u64>,
    /// The ticket of the read in flight, if any.
    in_flight: Option<u64>,
    /// The open window; `None` when closed.
    window: Option<Window>,
    /// When the latest interactive evidence for the run being looked for
    /// came.
    interactive: Option<Moment>,
    /// A verified identity read once, and when that read was applied.
    pending: Option<(Candidate, u64)>,
    /// The bound run's process, and whether it is stale. Its status lives
    /// in the hub alone: another producer may have changed it since.
    bound: Option<(ProcessIdentity, bool)>,
    /// The bound run's CLI.
    cli: Option<CliId>,
    /// A report or possible suspension invalidated the screen reader.
    reread: bool,
    /// Until when the screen stays unread: after a `clear`
    /// ([`CLEAR_READ_MS`]) or a reader that lost output.
    unread: Option<u64>,
    /// The command the bound run is in: the records' when the latest read
    /// that found it was issued. It takes the changes of no other.
    command: u64,
    /// When the bound run was found, or rebound to this pane.
    found: u64,
    /// When the latest read that found the bound run in front was issued.
    verified: u64,
    /// Failed reads in a row.
    failures: usize,
    /// The bound run has no exit wait: its registration failed, or it broke.
    watch_missing: bool,
    /// Failed exit registrations under this generation.
    watch_failures: usize,
    /// When a submit to a fresh run last made a check read.
    last_check: Option<u64>,
    /// When the last fresh mode edge or trusted attach state came, even while
    /// a run was in front: a run that replaces it may have caused it.
    last_edge: Option<Moment>,
    /// The latest submit or command start made, with no fresh run, while a
    /// window was still planning probes: the next window starts from it.
    restart: Option<u64>,
    /// When the latest read that found a process in front was issued. It
    /// outlives a window restart, and ends with the evidence.
    seen: Option<u64>,
    /// When the latest submit or command start came.
    last_command: Option<Moment>,
    /// When the latest attach state came.
    attached: Option<u64>,
    /// Lines entered with no fresh run whose command has not returned yet.
    /// A prompt return takes one off. A window that closes clears them only
    /// when the latest prompt return came after the latest submit or
    /// command start and no read since found a process: the shell is idle.
    waiting: usize,
    /// When the latest prompt return came.
    returned: Option<u64>,
    /// The latest prompt a resync told of. It counts no lines: those typed
    /// after it may be lost as well.
    prompted: Option<u64>,
    /// When the latest spaced window's reads began, or are to begin.
    spaced: Option<u64>,
    /// The current period of edge reads: its start and reads made in it.
    edges: Option<(u64, usize)>,
    /// The link dropped: nothing is read until a rebind.
    dropped: bool,
}

#[derive(Debug, Clone, Copy)]
struct Window {
    /// When the evidence that opened it came.
    opened: u64,
    /// When its last planned probe falls due.
    last: u64,
    /// The last planned probe has been issued.
    done: bool,
    /// The one confirmation allowed after the last planned probe was asked.
    late_confirm: bool,
}

impl Pane {
    const fn new(root: ProbeRoot, generation: RunGeneration) -> Self {
        Self {
            root,
            status: None,
            generation,
            badge: None,
            due: Vec::new(),
            in_flight: None,
            window: None,
            interactive: None,
            pending: None,
            bound: None,
            cli: None,
            reread: false,
            unread: None,
            command: 0,
            found: 0,
            verified: 0,
            failures: 0,
            watch_missing: false,
            watch_failures: 0,
            last_check: None,
            last_edge: None,
            restart: None,
            seen: None,
            last_command: None,
            attached: None,
            waiting: 0,
            returned: None,
            prompted: None,
            spaced: None,
            edges: None,
            dropped: false,
        }
    }

    /// Whether the records name `cli` and show a state.
    fn reported(&self, cli: &CliId, command: u64) -> bool {
        self.status.as_ref().is_some_and(|status| {
            let records = status.records();
            records.command() == command
                && records.app() == Some(cli.as_str())
                && records.effective().is_some()
        })
    }

    /// The bound run's process is gone, and its command's reports with it,
    /// up to `mark`, or all with none. A later command's stay for its own.
    fn forget_reports(&self, mark: Option<u64>) {
        if let Some(status) = &self.status {
            let mut records = status.records();
            if records.command() == self.command {
                let mark = mark.unwrap_or_else(|| records.mark());
                records.hand_over(mark);
            }
        }
    }

    /// Whether the records show a later command than `command`.
    fn holds_later(&self, command: u64) -> bool {
        self.status.as_ref().is_some_and(|status| {
            let records = status.records();
            records.command() > command && records.effective().is_some()
        })
    }

    fn shows_reports(&self) -> bool {
        self.status
            .as_ref()
            .is_some_and(|status| status.records().effective().is_some())
    }

    /// Asks for a read at `time`. One due within [`COALESCE_MS`] of it
    /// already serves both, at the earlier of the two times. Returns whether
    /// this added a read.
    fn at(&mut self, time: u64) -> bool {
        if self.dropped {
            return false;
        }
        if let Some(t) = self
            .due
            .iter_mut()
            .find(|t| t.abs_diff(time) <= COALESCE_MS)
        {
            // The first match is the earliest within reach, so every
            // earlier time is more than COALESCE_MS before `time`.
            *t = (*t).min(time);
            return false;
        }
        let i = self.due.partition_point(|&t| t < time);
        self.due.insert(i, time);
        true
    }

    /// Whether the open window still has planned probes to issue.
    fn planning(&self) -> bool {
        self.window.is_some_and(|w| !w.done)
    }

    /// Starts a window for evidence that came at `from`. Its probes fall no
    /// earlier than `floor`. One already past `now` is dropped when
    /// `covered`, because a read issued at `now` serves it, and otherwise
    /// read at `now`. A window whose probes are all covered that way has
    /// nothing left to plan, so the next evidence opens a full one.
    fn start(&mut self, from: u64, now: u64, floor: u64, covered: bool) {
        let mut last = from;
        for offset in PROBES_MS {
            let time = (from + offset).max(floor);
            last = time;
            if time > now {
                self.at(time);
            } else if !covered {
                self.at(now);
            }
        }
        self.window = Some(Window {
            opened: from,
            last,
            done: covered && last <= now,
            late_confirm: false,
        });
    }

    /// Opens a window for evidence at `now`, unless one is still planning
    /// probes. A run with no exit wait asks for it again at each read that
    /// does not end it, so its windows are spaced whatever the evidence.
    fn open(&mut self, now: u64) {
        if self.watch_missing {
            self.open_spaced(now);
        } else if !self.planning() {
            self.start(now, now, now, true);
        }
    }

    /// As [`open`](Self::open), at most once per [`CHECK_SPACING_MS`]: an
    /// early window keeps its time, and its reads wait for the spacing.
    fn open_spaced(&mut self, now: u64) {
        if !self.planning() {
            let floor = self.spacing(now);
            self.start(now, now, floor, true);
        }
    }

    /// When a spaced window opened at `now` may begin reading.
    fn spacing(&mut self, now: u64) -> u64 {
        let floor = self.spaced.map_or(now, |at| now.max(at + CHECK_SPACING_MS));
        self.spaced = Some(floor);
        floor
    }

    /// A submit or command start at `now` with no fresh run in front, or an
    /// attach state. A window still planning probes is never restarted: what
    /// came waits for it to end and then gets a window of its own.
    fn submit(&mut self, now: u64) {
        if self.planning() {
            self.restart = Some(now);
        } else {
            self.open(now);
        }
    }

    /// A fresh mode edge at `now` asks for a read, within the budget. A
    /// run with no exit wait gets none: its spaced window reads for it.
    /// Only an edge that adds a read uses the budget; one that merges into
    /// a read already due costs nothing.
    fn edge_read(&mut self, now: u64) {
        if self.watch_missing {
            return;
        }
        let (start, count) = match self.edges {
            Some((start, count)) if now < start + CHECK_SPACING_MS => (start, count),
            _ => (now, 0),
        };
        if count < EDGE_READS {
            let added = self.at(now + MODE_EDGE_MS);
            self.edges = Some((start, count + usize::from(added)));
        } else {
            self.edges = Some((start, count));
            self.at(start + CHECK_SPACING_MS);
        }
    }

    /// A read left at `now`. Once it carries the window's last planned
    /// probe, a command remembered during the window starts the next one
    /// from its own time. The evidence stays: a submit is not the end of a
    /// command, and the CLI it started may already have shown its own.
    fn issued(&mut self, now: u64) {
        let Some(window) = &mut self.window else {
            return;
        };
        // The last planned probe may have left early, pulled forward by an
        // edge and taken with another pane's batch: once nothing due is at
        // or before it, every planned probe has left.
        let last = window.last;
        if window.done || (last > now + COALESCE_MS && self.due.iter().any(|&t| t <= last)) {
            return;
        }
        window.done = true;
        if let Some(from) = self.restart.take() {
            let floor = self.floor(now);
            self.start(from, now, floor, true);
        }
    }

    /// When a remembered command's window may begin reading at `now`: at
    /// once, or after the spacing for a run with no exit wait.
    fn floor(&mut self, now: u64) -> u64 {
        if self.watch_missing {
            self.spacing(now)
        } else {
            now
        }
    }

    /// Schedules the next retry of a stale run on the active counter: the
    /// exit wait's when it is missing, the reads' otherwise.
    fn retry(&mut self, watch: bool, now: u64) {
        let counter = if watch {
            &mut self.watch_failures
        } else {
            &mut self.failures
        };
        let delay = RETRIES_MS.get(*counter).copied();
        *counter += 1;
        if let Some(delay) = delay {
            self.at(now + delay);
        }
    }

    /// Asks for the bound run's exit wait again if it has none. The wait
    /// checks the process itself, so any read that did not end the run will do.
    fn wait_again(&mut self, session: SessionId) -> Option<Action> {
        let (process, _) = self.bound?;
        std::mem::take(&mut self.watch_missing).then_some(Action::WatchExit {
            session,
            generation: self.generation,
            process,
        })
    }

    /// A read issued at `issued` saw the command end: the evidence that
    /// came before it goes, and later evidence stays for the next command.
    fn forget_before(&mut self, issued: u64) {
        self.interactive = self.interactive.filter(|seen| seen.at >= issued);
        self.last_edge = self.last_edge.filter(|seen| seen.at >= issued);
        self.pending = None;
        self.seen = None;
    }

    /// A read issued at `issued` verified a prompt return, and the pane
    /// moved to `generation`. Evidence that came after the read left
    /// belongs to the next command and opens its window.
    fn prompt_returned(&mut self, generation: RunGeneration, issued: u64, now: u64) {
        let after = |seen: &Moment| seen.at >= issued;
        let edge = self.last_edge.filter(after);
        let interactive = self.interactive.filter(after).max(edge);
        let command = self.last_command.filter(after);
        self.advance(generation);
        self.last_edge = edge;
        self.interactive = interactive;
        if let Some(from) = [interactive, command].into_iter().flatten().min() {
            self.start(from.at, now, now, false);
            if let Some(edge) = edge {
                self.at((edge.at + MODE_EDGE_MS).max(now));
            }
        }
        // What the next program reported while the read was out waits for it.
        if self.window.is_none() && self.shows_reports() {
            self.open(now);
        }
    }

    /// The run ended while a window looks on, for a command after it: the
    /// window goes on with its remaining probes. A fresh mode edge or an attach
    /// state since it opened is the new run's interactive evidence.
    fn run_replaced(&mut self, generation: RunGeneration) {
        let (window, restart) = (self.window, self.restart);
        let due = std::mem::take(&mut self.due);
        self.advance(generation);
        (self.window, self.restart, self.due) = (window, restart, due);
        self.interactive = window.and_then(|w| self.last_edge.filter(|edge| edge.at >= w.opened));
    }

    /// A read found another process in the bound run's place. The reports up
    /// to `mark`, taken when it left, were the old program's. What the new one
    /// reported since is kept, and a window finds its run.
    fn replaced(&mut self, generation: RunGeneration, mark: u64, now: u64) {
        self.forget_reports(Some(mark));
        self.run_replaced(generation);
        if self.shows_reports() {
            self.open(now);
        }
    }

    /// The run's exit wait told its end. The attach state may show what came
    /// after the run.
    fn run_exited(&mut self, generation: RunGeneration) {
        let last = self.window.map(|window| window.last);
        if !self.attach_unread() {
            self.advance(generation);
            return;
        }
        self.run_replaced(generation);
        // The read in flight is void. It may have been the last.
        if let Some(last) = last.filter(|_| self.due.is_empty()) {
            self.at(last);
        }
    }

    /// The run was found gone when its wait was asked for. A window with
    /// probes left may be looking for the command after it.
    fn run_gone(&mut self, generation: RunGeneration) {
        if self.due.is_empty() {
            self.advance(generation);
        } else {
            self.run_replaced(generation);
        }
    }

    /// A new generation: everything looked for under the old one goes.
    fn advance(&mut self, generation: RunGeneration) {
        self.generation = generation;
        // The hub drops the badge with the generation.
        self.badge = None;
        self.due.clear();
        self.in_flight = None;
        self.window = None;
        self.interactive = None;
        self.pending = None;
        self.seen = None;
        self.bound = None;
        self.cli = None;
        self.unread = None;
        self.failures = 0;
        self.watch_missing = false;
        self.watch_failures = 0;
        self.restart = None;
    }

    /// Whether an attach state came and no read has found the run since: that
    /// would have ended the window.
    fn attach_unread(&self) -> bool {
        let opened = self.window.map(|window| window.opened);
        opened.is_some_and(|opened| self.attached.is_some_and(|at| at >= opened))
    }

    fn fresh_run(&self) -> bool {
        self.bound.is_some_and(|(_, stale)| !stale)
    }

    fn stale_run(&self) -> bool {
        self.bound.is_some_and(|(_, stale)| stale)
    }

    /// The window ends, and its evidence with it.
    fn close(&mut self) {
        self.window = None;
        self.pending = None;
        self.interactive = None;
        self.last_edge = None;
        self.seen = None;
    }

    /// A read issued at `issued` found the fresh run, so nothing more is read.
    /// If the shell came back to its prompt since the read left, the read may
    /// have looked before that: the run may be a stopped job by now, or another
    /// program in front. The prompt then counts as if it came after the read.
    fn found_again(&mut self, issued: u64, now: u64) {
        self.verified = issued;
        let returned = self.returned.max(self.prompted).filter(|&at| at >= issued);
        if returned.is_some() && self.window.is_some_and(|window| window.opened >= issued) {
            // A window has been opened since, by the prompt or what followed.
            return;
        }
        self.due.clear();
        self.restart = None;
        if let Some(at) = returned {
            // An edge since the prompt belongs to what came after it.
            let edge = self.last_edge;
            self.close();
            self.last_edge = edge;
            // The reads just cleared may have waited for a time of their own.
            let floor = match self.spaced {
                Some(begin) if begin > now => begin,
                _ => self.spacing(now),
            };
            self.start(at, now, floor, false);
        }
    }

    /// Whether the shell came back to its prompt between the latest read that
    /// found the fresh run and one issued at `issued`.
    fn left_run(&self, issued: u64) -> bool {
        let since = self.verified..=issued;
        let mut prompts = [self.returned, self.prompted].into_iter().flatten();
        self.fresh_run() && prompts.any(|at| since.contains(&at))
    }

    /// Whether the run is stale and the shell came back to its prompt since a
    /// read found it: what the terminal shows then is not the run's.
    fn left_behind(&self) -> bool {
        self.stale_run() && self.unverified_since_prompt()
    }

    /// Whether the shell came back to its prompt since a read found the bound
    /// run.
    fn unverified_since_prompt(&self) -> bool {
        let prompt = self.returned.max(self.prompted);
        self.bound.is_some() && prompt.is_some_and(|at| at >= self.verified)
    }

    /// Once nothing more is due, a command remembered during the window
    /// gets its window now. [`issued`](Self::issued) normally starts it
    /// first; this is the latest point, so a remembered command is never
    /// lost. Its probes already past share one read now, so the window
    /// never stays open with nothing due.
    /// Otherwise the window closes: a first sample that was never
    /// confirmed, and the window's evidence, are forgotten with it, and the
    /// next evidence opens a new window.
    fn settle(&mut self, now: u64) {
        if !self.due.is_empty() || self.in_flight.is_some() {
            return;
        }
        if let Some(from) = self.restart.take() {
            let floor = self.floor(now);
            self.start(from, now, floor, false);
            return;
        }
        if self.returned.is_some_and(|at| {
            self.seen.is_none_or(|seen| at >= seen)
                && self.last_command.is_none_or(|command| at > command.at)
        }) {
            // Nothing was in front since the shell came back to its
            // prompt: it is idle, and lines a pager read count against no
            // later command. A command whose reads found no process, a
            // builtin or one that could not be read, has not returned.
            self.waiting = 0;
        }
        self.close();
        if self.badge.is_some() && self.failures == 0 {
            // A badge has no exit wait, and a shell without marks says
            // nothing when its program ends: read again until it is gone.
            // On a grid, so the badged panes are read in one batch. A read
            // that fails retries as usual and then waits for evidence.
            self.at((now / BADGE_RECHECK_MS + 1) * BADGE_RECHECK_MS);
        }
    }
}

/// The producer's per-pane decisions (see the module documentation).
#[derive(Debug, Default)]
pub struct RunTracker {
    panes: HashMap<SessionId, Pane>,
    followed: HashMap<SessionId, Followed>,
    last_ticket: u64,
    /// The last status report's number.
    reports: u64,
    /// Evidence taken so far, in every pane.
    order: u64,
}

impl RunTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// The attach path claimed `session` for the observer at `generation`.
    pub fn track(&mut self, session: SessionId, root: ProbeRoot, generation: RunGeneration) {
        self.panes.insert(session, Pane::new(root, generation));
    }

    /// The records of the session of a tracked pane.
    pub fn keep(&mut self, session: SessionId, status: Arc<PaneStatus>) {
        if let Some(pane) = self.panes.get_mut(&session) {
            pane.status = Some(status);
        }
    }

    /// The attach path claimed `session` with no process to read.
    pub fn follow(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        status: Arc<PaneStatus>,
    ) {
        let pane = Followed {
            generation,
            command: None,
            status,
            ends: None,
            down: None,
        };
        self.followed.insert(session, pane);
    }

    /// Whether the pane is known by its reports alone.
    pub fn follows(&self, session: SessionId) -> bool {
        self.followed.contains_key(&session)
    }

    /// One change of a followed pane's records, received at `now`. `painted`
    /// when a holder's picture made it.
    pub fn follow_report(
        &mut self,
        batch: &mut Batch<'_>,
        session: SessionId,
        command: u64,
        change: StatusChange,
        painted: bool,
        now: u64,
    ) {
        if self.followed.get(&session).is_some_and(|pane| {
            pane.command.is_some_and(|last| last != command)
                || (matches!(change, StatusChange::Report { .. }) && pane.due(now))
        }) {
            self.end_followed(batch, session);
        }
        let Some(pane) = self.followed.get_mut(&session) else {
            return;
        };
        let result = match change {
            StatusChange::Report {
                report,
                at,
                restored,
            } => {
                self.reports += 1;
                let stamp = Stamp {
                    seq: self.reports,
                    at,
                };
                batch
                    .followed_report(
                        session,
                        pane.generation,
                        &report,
                        stamp,
                        painted || restored,
                    )
                    .and_then(|generation| {
                        pane.command = Some(command);
                        if generation != pane.generation {
                            (pane.generation, pane.ends) = (generation, None);
                        }
                        if report.state == tauminus_domain::osc_status::StatusState::Clear {
                            // A second `clear` does not wind the clock back.
                            // While the link is down it starts once it is up.
                            let from = pane.down.unwrap_or(now);
                            pane.ends.get_or_insert(from + CLEAR_ENDS_MS);
                        } else {
                            pane.ends = None;
                        }
                        if restored {
                            batch.mark_restored(session, pane.generation, None)?;
                        }
                        Ok(())
                    })
                    // Read after the link dropped: still last known.
                    .and_then(|()| match pane.down {
                        Some(_) => batch.mark_stale(session, pane.generation),
                        None => Ok(()),
                    })
            }
            StatusChange::Gap => batch.followed_gap(session, pane.generation),
            StatusChange::StillWorking { .. } => Ok(()),
        };
        // The managed path took the pane, or it ended.
        if matches!(result, Err(Rejected::Managed | Rejected::UnknownSession)) {
            self.followed.remove(&session);
        }
    }

    /// A followed pane's connection was lost or is back at `now`. Lost: its
    /// run is stale, not ended. Back: the same run, and what was left of a
    /// `clear`'s wait.
    pub fn link(&mut self, batch: &mut Batch<'_>, session: SessionId, up: bool, now: u64) {
        let Some(pane) = self.followed.get_mut(&session) else {
            return;
        };
        let result = if up {
            if let Some(since) = pane.down.take() {
                pane.ends = pane.ends.map(|ends| ends + now.saturating_sub(since));
            }
            batch.reports_back(session, pane.generation)
        } else {
            pane.down.get_or_insert(now);
            batch.mark_stale(session, pane.generation)
        };
        if result.is_err() {
            self.followed.remove(&session);
        }
    }

    /// A followed pane's command ended: its run goes.
    pub fn end_followed(&mut self, batch: &mut Batch<'_>, session: SessionId) {
        let Some(pane) = self.followed.get_mut(&session) else {
            return;
        };
        pane.command = None;
        pane.ends = None;
        match batch.advance(session, pane.generation) {
            Ok(next) => pane.generation = next,
            Err(_) => {
                self.followed.remove(&session);
            }
        }
    }

    /// When the next wait is over: a followed run ends after its `clear`, or
    /// a bound run's screen may be read again.
    pub fn next_end(&self) -> Option<u64> {
        self.followed
            .values()
            .filter(|pane| pane.down.is_none())
            .filter_map(|pane| pane.ends)
            .chain(self.panes.values().filter_map(|pane| pane.unread))
            .min()
    }

    /// Ends the followed runs whose `clear` is [`CLEAR_ENDS_MS`] old, and lets
    /// the screens whose wait is over be read.
    pub fn end_due(&mut self, batch: &mut Batch<'_>, now: u64) {
        for pane in self.panes.values_mut() {
            pane.unread.take_if(|until| *until <= now);
        }
        let due: Vec<_> = self
            .followed
            .iter()
            .filter(|(_, pane)| pane.due(now))
            .map(|(&session, _)| session)
            .collect();
        for session in due {
            self.end_followed(batch, session);
        }
    }

    /// Drains the command's changes if bound or followed, otherwise looks for its run.
    pub fn reported(&mut self, session: SessionId, command: u64, now: u64) -> Vec<StatusChange> {
        self.drain_reports(session, command, now).0
    }

    /// A followed pane's changes and their arrival times are taken together.
    pub(super) fn drain_reports(
        &mut self,
        session: SessionId,
        command: u64,
        now: u64,
    ) -> (Vec<StatusChange>, Arrivals) {
        if let Some(pane) = self.followed.get(&session) {
            let mut records = pane.status.records();
            if records.command() != command {
                return (Vec::new(), Vec::new());
            }
            return (records.drain(), pane.status.take_arrivals());
        }
        (self.tracked_reports(session, command, now), Vec::new())
    }

    fn tracked_reports(&mut self, session: SessionId, command: u64, now: u64) -> Vec<StatusChange> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Vec::new();
        };
        let Some(status) = pane.status.clone() else {
            return Vec::new();
        };
        let shows = {
            let mut records = status.records();
            if records.command() != command {
                return Vec::new();
            }
            if pane.bound.is_some() && command == pane.command {
                return records.drain();
            }
            pane.bound.is_some() || records.effective().is_some()
        };
        if shows && !pane.dropped {
            pane.open(now);
        }
        Vec::new()
    }

    /// Whether the pane's bound run is in `command`, so what that command left
    /// is its own.
    pub fn runs(&self, session: SessionId, command: u64) -> bool {
        self.panes
            .get(&session)
            .is_some_and(|pane| pane.bound.is_some() && pane.command == command)
    }

    /// Applies one change of the pane's records to its bound run. A report
    /// of another product is refused and changes nothing.
    pub fn apply_report(
        &mut self,
        batch: &mut Batch<'_>,
        session: SessionId,
        change: StatusChange,
        now: u64,
    ) {
        let Some(pane) = self.panes.get_mut(&session) else {
            return;
        };
        let Some((process, _)) = pane.bound else {
            return;
        };
        let generation = pane.generation;
        let _ = match change {
            StatusChange::Report {
                report,
                at,
                restored,
            } => {
                self.reports += 1;
                let stamp = Stamp {
                    seq: self.reports,
                    at,
                };
                batch
                    .status_report(session, generation, process, &report, stamp)
                    .and_then(|changed| {
                        // A report that changed nothing leaves the reader be.
                        pane.reread |= changed;
                        if changed {
                            pane.unread = (report.state
                                == tauminus_domain::osc_status::StatusState::Clear)
                                .then_some(now + CLEAR_READ_MS);
                        }
                        if restored {
                            batch.restored(session, generation, process)?;
                        }
                        Ok(())
                    })
            }
            StatusChange::Gap => batch.status_gap(session, generation, process),
            // An observed run has no hook whose question it would answer.
            StatusChange::StillWorking { .. } => Ok(()),
        };
    }

    /// Applies what waits in the records of a pane with a bound run of their
    /// command: what was queued at this moment, so output never holds a bind or
    /// an exit.
    fn apply_kept(&mut self, batch: &mut Batch<'_>, session: SessionId, cli: &CliId, now: u64) {
        let Some(pane) = self.panes.get(&session) else {
            return;
        };
        let Some(status) = &pane.status else {
            return;
        };
        let changes = {
            let mut records = status.records();
            if records.command() != pane.command {
                return;
            }
            records.expect(cli.as_str());
            records.drain()
        };
        for change in changes {
            self.apply_report(batch, session, change, now);
        }
    }

    /// The attach path rebound `from` to `to` with [`Batch::rebind`], which
    /// returned `rebound`. A run the hub kept stays bound, stale, until a
    /// read verifies it again; the reconnect opens a window for that read.
    ///
    /// Call it in the same [`ObservationHub::batch`](super::ObservationHub::batch)
    /// as [`Batch::rebind`], with no other call for `from` between them. The
    /// hub already refuses `from` there: an exit or a read handled in between
    /// is rejected, and the tracker forgets the pane or drops the call, so it
    /// would lose a run the hub kept.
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
        if kept && let Some((process, cli)) = old.and_then(|p| Some((p.bound?.0, p.cli))) {
            pane.cli = cli;
            pane.bound = Some((process, true));
            pane.found = now;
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

    /// Start a new generation. An unbound pane keeps its early reports
    /// across a resync because the pump recorded them before queuing notices.
    pub fn reset(&mut self, batch: &mut Batch<'_>, session: SessionId) -> Vec<Action> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Vec::new();
        };
        match batch.advance(session, pane.generation) {
            Ok(next) => {
                if pane.bound.is_some() {
                    pane.forget_reports(None);
                }
                pane.advance(next);
                vec![Action::DropWatch { session }]
            }
            Err(rejected) => self.lost(session, rejected),
        }
    }

    /// The session's link dropped. Its run turns stale here and in the hub
    /// and keeps its identity for [`rebind`](Self::rebind); nothing is read,
    /// and a read in flight changes nothing. Disconnect is not an exit, so
    /// the wait stays.
    pub fn disconnected(&mut self, batch: &mut Batch<'_>, session: SessionId) -> Vec<Action> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Vec::new();
        };
        if let Err(rejected) = batch.mark_stale(session, pane.generation) {
            return self.lost(session, rejected);
        }
        if let Some((_, stale)) = &mut pane.bound {
            *stale = true;
        }
        pane.dropped = true;
        pane.due.clear();
        pane.in_flight = None;
        pane.window = None;
        pane.interactive = None;
        pane.pending = None;
        pane.seen = None;
        pane.restart = None;
        Vec::new()
    }

    /// The session ended, or the managed path took it over. Drop its wait.
    /// For a dropped link this comes after its reconnect window, never at
    /// the drop: a later [`rebind`](Self::rebind) needs the run kept here.
    pub fn forget(&mut self, session: SessionId) -> Vec<Action> {
        self.followed.remove(&session);
        if self.panes.remove(&session).is_some() {
            vec![Action::DropWatch { session }]
        } else {
            Vec::new()
        }
    }

    /// The switch went off: every wait goes and no work is left.
    pub fn shutdown(&mut self) -> Vec<Action> {
        // A followed pane has no wait, and its claim goes the same way.
        let followed = self.followed.drain().map(|(session, _)| session);
        self.panes
            .drain()
            .map(|(session, _)| session)
            .chain(followed)
            .map(|session| Action::DropWatch { session })
            .collect()
    }

    /// Evidence from the session path at `now`.
    pub fn evidence(&mut self, session: SessionId, evidence: Evidence, now: u64) {
        let Some(pane) = self.panes.get_mut(&session) else {
            return;
        };
        if pane.dropped {
            return;
        }
        self.order += 1;
        let seen = Moment {
            at: now,
            order: self.order,
        };
        match evidence {
            Evidence::Attach { interactive } => {
                // It stands for all that came before it. The run in front may
                // have been replaced unseen, so it counts for the next one too.
                pane.interactive = interactive.then_some(seen);
                pane.last_edge = pane.interactive;
                pane.attached = Some(now);
                // Nor does the read in flight count: it may have found the
                // program from before.
                pane.in_flight = None;
                pane.submit(now);
            }
            Evidence::Reconnect => pane.open(now),
            Evidence::Suspend => {
                if pane.bound.is_some() {
                    pane.prompted = Some(now);
                    pane.reread = true;
                    pane.open_spaced(now);
                }
            }
            Evidence::CommandStart => {
                let earlier = pane.last_command.replace(seen);
                if pane.fresh_run() {
                    pane.open_spaced(now);
                } else if pane.restart.is_some()
                    || pane.waiting == 0
                    || pane
                        .window
                        .is_none_or(|w| earlier.is_none_or(|command| command.at < w.opened))
                {
                    // Like a submit: a window still planning keeps it for
                    // the next one. The `C` of the submit that opened this
                    // window, or came during it with nothing waiting, is
                    // that command's own and starts nothing new. With no
                    // entered line left, no earlier submit can own it.
                    pane.submit(now);
                }
            }
            Evidence::PromptReturn => {
                // The command ended: its evidence binds nothing after it.
                // A command typed ahead and waiting starts now, when the
                // shell runs it: Bash before 4.4 sends no `C` mark for it.
                // Lines still waiting mean one was typed ahead: it starts
                // now even when its own Enter already opened the window
                // that is planning. One event is one return (see
                // `Evidence::PromptReturn`); when two reach here for one,
                // the count reaches zero early, and in a shell that sends
                // `C` the next `C` still counts as a new command.
                pane.last_edge = None;
                pane.seen = None;
                pane.waiting = pane.waiting.saturating_sub(1);
                pane.returned = Some(now);
                pane.restart = pane.restart.map(|_| now);
                if pane.waiting > 0 && !pane.fresh_run() && pane.planning() {
                    pane.restart = Some(now);
                }
                if pane.bound.is_none() {
                    pane.interactive = None;
                    pane.pending = None;
                }
                if pane.fresh_run() {
                    pane.open_spaced(now);
                } else {
                    pane.open(now);
                }
            }
            // A fresh run in front owns its Enter and its modes: a TUI's
            // input opens no window. A stale one is checked again, so `fg`
            // after Ctrl+Z verifies the stopped run.
            Evidence::Submit if !pane.fresh_run() => {
                pane.last_command = Some(seen);
                pane.waiting += 1;
                pane.submit(now);
            }
            Evidence::Submit => {
                pane.last_command = Some(seen);
                if pane
                    .last_check
                    .is_none_or(|at| now >= at + CHECK_SPACING_MS)
                {
                    pane.last_check = Some(now);
                    pane.at(now + CHECK_MS);
                }
            }
            Evidence::ModeEdge { fresh: true } if !pane.fresh_run() => {
                pane.last_edge = Some(seen);
                pane.interactive = Some(seen);
                pane.open(now);
                pane.edge_read(now);
            }
            Evidence::ModeEdge { fresh: true } => pane.last_edge = Some(seen),
            Evidence::ModeEdge { fresh: false } => {}
        }
    }

    /// The shell came back to its prompt at `at`. A resync says so before its
    /// own [`Evidence::Attach`], as the [`Evidence::PromptReturn`] may be among
    /// what it stands for. One known already changes nothing.
    pub fn came_back(&mut self, session: SessionId, at: u64) {
        if let Some(pane) = self.panes.get_mut(&session) {
            pane.reread |= pane.bound.is_some() && at >= pane.verified;
            pane.prompted = pane.prompted.max(Some(at));
        }
    }

    /// The pane's bound run, stale or not, the generation it is bound
    /// under, and when it was found.
    pub fn bound(&self, session: SessionId) -> Option<(RunGeneration, ProcessIdentity, u64)> {
        let pane = self.panes.get(&session)?;
        pane.bound
            .map(|(process, _)| (pane.generation, process, pane.found))
    }

    /// Keeps the screen of `session` unread until `until`.
    pub fn rest(&mut self, session: SessionId, until: u64) {
        if let Some(pane) = self.panes.get_mut(&session) {
            pane.unread = pane.unread.max(Some(until));
        }
    }

    /// The bound run whose screen is to be read, and its CLI: not while its
    /// link is down, nor while its program reports itself with OSC 7501 or has
    /// just withdrawn its report, nor just after a reader lost output, nor
    /// while it is stale behind a prompt of the shell, until a read finds it in front again.
    pub fn screen_to_read(&self, session: SessionId) -> Option<(RunGeneration, &CliId)> {
        let pane = self.panes.get(&session)?;
        let cli = pane.cli.as_ref()?;
        let hidden = pane.dropped
            || pane.unread.is_some()
            || pane.left_behind()
            || pane.reported(cli, pane.command);
        (pane.bound.is_some() && !hidden).then_some((pane.generation, cli))
    }

    /// Whether the shell came back to its prompt and no read has found the
    /// bound run in front since: what the terminal shows may be another
    /// program's, so nothing its screen says counts.
    pub fn at_prompt(&self, session: SessionId) -> bool {
        self.panes
            .get(&session)
            .is_some_and(Pane::unverified_since_prompt)
    }

    pub(super) fn take_screen_restore(&self, session: SessionId) -> bool {
        self.panes
            .get(&session)
            .and_then(|pane| pane.status.as_ref())
            .is_some_and(|status| status.take_screen_restore())
    }

    /// Whether the old reader and any signals it queued must be discarded.
    pub fn take_reread(&mut self, session: SessionId) -> bool {
        self.panes
            .get_mut(&session)
            .is_some_and(|pane| std::mem::take(&mut pane.reread))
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
            pane.issued(now);
            self.last_ticket += 1;
            pane.in_flight = Some(self.last_ticket);
            let (reports, command) = pane.status.as_ref().map_or((0, 0), |status| {
                let records = status.records();
                (records.mark(), records.command())
            });
            probes.insert(
                session,
                Probe {
                    session,
                    root: pane.root,
                    generation: pane.generation,
                    ticket: self.last_ticket,
                    issued: now,
                    reports,
                    command,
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
        let suspended = matches!(read, ForegroundRead::Unavailable(Unavailable::Suspended));
        // The shell is in front of the job it stopped: a badge names it no more.
        if suspended
            && pane.badge.take().is_some()
            && let Err(rejected) = batch.recognize(session, pane.generation, None)
        {
            return self.lost(session, rejected);
        }
        match read {
            ForegroundRead::NoForeground => {
                if let Some(status) = &pane.status {
                    let mut records = status.records();
                    if records.command() == probe.command {
                        records.drop_aside(probe.reports);
                        records.hand_over(probe.reports);
                    }
                }
                pane.failures = 0;
                pane.pending = None;
                if pane.badge.take().is_some()
                    && let Err(rejected) = batch.recognize(session, pane.generation, None)
                {
                    return self.lost(session, rejected);
                }
                if pane.bound.is_some() {
                    // A verified prompt return ends the run.
                    match batch.advance(session, pane.generation) {
                        Ok(next) => pane.prompt_returned(next, probe.issued, now),
                        Err(rejected) => return self.lost(session, rejected),
                    }
                    actions.push(Action::DropWatch { session });
                } else if pane.seen.is_some() {
                    // A shell without marks: idle after a process in front
                    // means that command ended.
                    pane.forget_before(probe.issued);
                }
                // Otherwise the first idle is inconclusive: the window goes on.
            }
            ForegroundRead::OtherProcess | ForegroundRead::OneShot(_) => {
                pane.seen = Some(probe.issued);
                let badge = match read {
                    ForegroundRead::OneShot(one_shot) => Some(one_shot.cli),
                    _ => None,
                };
                if pane.bound.is_none()
                    && pane.badge != badge
                    && let Err(rejected) = batch.recognize(session, pane.generation, badge.clone())
                {
                    return self.lost(session, rejected);
                }
                if pane.bound.is_none() {
                    pane.badge = badge;
                }
                if pane.left_run(probe.issued) {
                    // Not the run's own tool: the run was stopped, and this
                    // program was started after it.
                    if let Some((_, stale)) = &mut pane.bound {
                        *stale = true;
                    }
                    if let Err(rejected) = batch.mark_stale(session, pane.generation) {
                        return self.lost(session, rejected);
                    }
                }
                if pane.stale_run() {
                    // Perhaps the run's own tool in front: keep retrying.
                    let watch = pane.watch_missing;
                    pane.retry(watch, now);
                } else {
                    pane.failures = 0;
                }
            }
            ForegroundRead::Candidate(candidate) => {
                pane.failures = 0;
                match self.candidate(batch, candidate, probe, now) {
                    Ok(more) => actions.extend(more),
                    Err(rejected) => return self.lost(session, rejected),
                }
                if let Some(pane) = self.panes.get_mut(&session) {
                    pane.seen = Some(probe.issued);
                }
            }
            ForegroundRead::Unavailable(_) | ForegroundRead::Failed(_) => {
                // The shell is at its prompt with the job stopped, also in a
                // shell that sends no marks: that is a return to the prompt.
                if suspended {
                    pane.prompted = pane.prompted.max(Some(probe.issued));
                }
                if let Err(rejected) = self.failed(batch, session, now) {
                    return self.lost(session, rejected);
                }
            }
        }
        if let Some(pane) = self.panes.get_mut(&session) {
            // Whatever is in front, the run may end without any input.
            actions.extend(pane.wait_again(session));
            pane.settle(now);
            // A command ended while the read was out: what the next one
            // reported waits for a read of its own.
            if !pane.dropped && pane.holds_later(probe.command) {
                pane.open(now);
            }
        }
        actions
    }

    fn candidate(
        &mut self,
        batch: &mut Batch<'_>,
        candidate: Candidate,
        probe: Probe,
        now: u64,
    ) -> Result<Vec<Action>, Rejected> {
        let session = probe.session;
        let Some(pane) = self.panes.get_mut(&session) else {
            return Ok(Vec::new());
        };
        let mut actions = Vec::new();
        if pane
            .badge
            .as_ref()
            .is_some_and(|badge| *badge != candidate.cli)
        {
            // Another product in front: the badge's CLI is gone. The new
            // one gets its own badge once confirmed.
            batch.recognize(session, pane.generation, None)?;
            pane.badge = None;
        }
        if let Some((process, stale)) = &mut pane.bound {
            if *process == candidate.process {
                // The run is still in front: freshen it and stop reading.
                // Only the stale flag changes: what another producer
                // reported since stays.
                if *stale {
                    *stale = false;
                    batch.mark_fresh(session, pane.generation, *process)?;
                }
                let process = *process;
                if let Some(status) = &pane.status {
                    status.records().drop_aside(probe.reports);
                }
                pane.found_again(probe.issued, now);
                if pane.watch_missing {
                    pane.watch_missing = false;
                    actions.push(Action::WatchExit {
                        session,
                        generation: pane.generation,
                        process,
                    });
                }
                // Still in front after what the records took for a command's
                // end, such as a mark it wrote itself.
                if pane.command != probe.command {
                    pane.command = probe.command;
                    self.apply_kept(batch, session, &candidate.cli, now);
                }
                return Ok(actions);
            }
            // Another identity ends the run; look for the new one.
            let next = batch.advance(session, pane.generation)?;
            pane.replaced(next, probe.reports, now);
            actions.push(Action::DropWatch { session });
        }
        // The second read must have sampled at least MIN_APART_MS after
        // the first was applied: a slow first read may have sampled late.
        let sampled = pane
            .pending
            .as_ref()
            .and_then(|(first, at)| (*first == candidate).then_some(*at));
        let confirmed = sampled.is_some_and(|at| probe.issued >= at + MIN_APART_MS);
        let interactive =
            pane.interactive.is_some() || pane.reported(&candidate.cli, probe.command);
        if confirmed && interactive {
            let status = RunStatus::found(candidate.cli.clone());
            batch.report(session, pane.generation, candidate.process, status)?;
            // The run replaces the badge in the hub.
            pane.badge = None;
            pane.bound = Some((candidate.process, false));
            pane.cli = Some(candidate.cli.clone());
            pane.command = probe.command;
            pane.found = now;
            pane.verified = probe.issued;
            pane.pending = None;
            pane.due.clear();
            pane.restart = None;
            actions.push(Action::WatchExit {
                session,
                generation: pane.generation,
                process: candidate.process,
            });
            // Bind first, then what the CLI reported meanwhile: the row
            // starts at it.
            self.apply_kept(batch, session, &candidate.cli, now);
            return Ok(actions);
        }
        if confirmed && pane.badge.as_ref() != Some(&candidate.cli) {
            // A verified product in front with no interactive evidence: a
            // one-shot, or a first screen (a question, sign-in) that turns
            // no mode on. Its badge marks the pane and grants nothing; a
            // fresh mode edge later still finds the run, which replaces it.
            batch.recognize(session, pane.generation, Some(candidate.cli.clone()))?;
            pane.badge = Some(candidate.cli.clone());
        }
        if sampled.is_none() {
            // A new identity: evidence from before the latest submit or
            // command start may be an earlier command's. With none
            // recorded, everything stays. A later Enter changes nothing,
            // because only a first sample filters.
            if let Some(command) = pane.last_command {
                pane.interactive = pane.interactive.filter(|&seen| seen > command);
                pane.last_edge = pane.last_edge.filter(|&seen| seen > command);
            }
            pane.pending = Some((candidate, now));
        }
        // Confirm unless the window reads again in time anyway. Without
        // interactive evidence, the window's own probes give it a chance
        // to arrive; a confirmation alone cannot supply it. After the last
        // planned probe only one confirmation is allowed, so an identity
        // that keeps changing cannot keep the window reading.
        let first = sampled.unwrap_or(now);
        let confirm = first + CONFIRM_MS;
        let soon = pane
            .due
            .iter()
            .any(|&t| t >= first + MIN_APART_MS && t <= confirm);
        if !confirmed && !soon && interactive {
            let allowed = match &mut pane.window {
                Some(window) if window.done => !std::mem::replace(&mut window.late_confirm, true),
                Some(_) => true,
                None => false,
            };
            if allowed {
                pane.at(confirm.max(now + 1));
            }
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
        if let Some((_, stale)) = &mut pane.bound
            && !*stale
        {
            *stale = true;
            batch.mark_stale(session, pane.generation)?;
        }
        pane.retry(false, now);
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
        now: u64,
    ) -> Vec<Action> {
        self.ended(batch, session, generation, process, now, Pane::run_exited)
    }

    fn ended(
        &mut self,
        batch: &mut Batch<'_>,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
        now: u64,
        go_on: impl FnOnce(&mut Pane, RunGeneration),
    ) -> Vec<Action> {
        let Some(pane) = self.panes.get_mut(&session) else {
            return Vec::new();
        };
        if pane.generation != generation {
            return Vec::new();
        }
        match batch.exited(session, generation, process) {
            Ok(next) => {
                pane.forget_reports(None);
                go_on(pane, next);
                if !pane.dropped && pane.shows_reports() {
                    pane.open(now);
                }
                vec![Action::DropWatch { session }]
            }
            Err(Rejected::IdentityChanged) => Vec::new(),
            Err(rejected) => self.lost(session, rejected),
        }
    }

    /// A wait could not be registered for the run bound under `generation`, or
    /// was lost since.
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
            ExitWatchError::Gone => {
                self.ended(batch, session, generation, process, now, Pane::run_gone)
            }
            ExitWatchError::Unavailable(_) | ExitWatchError::Failed(_) => {
                match self.watch_lost(batch, session, generation, process, now) {
                    Ok(()) => Vec::new(),
                    Err(rejected) => self.lost(session, rejected),
                }
            }
        }
    }

    /// The bound run has no exit wait. It is stale until a read verifies it
    /// again. That read, and any other that does not end the run, asks for the
    /// wait again. Retries run on their own counter: a good read resets
    /// `failures`, so sharing it would retry forever. When they run out, the
    /// run stays stale and the reads after the next submit ask again.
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
        let Some((bound, stale)) = &mut pane.bound else {
            return Ok(());
        };
        if *bound != process {
            return Ok(());
        }
        pane.watch_missing = true;
        if !*stale {
            *stale = true;
            batch.mark_stale(session, generation)?;
        }
        pane.retry(true, now);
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

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One agent pane's screen and what it shows, with no I/O: the worker in
//! [`crate::tap`] feeds it and asks when to evaluate.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tauminus_app::ports::{PaneSignal, RuleRef};
use tauminus_domain::TerminalSize;
use tauminus_domain::agent_status::{Evidence, HostTime, ScreenReport, Stamp};
use tauminus_domain::osc_status::{OscScanner, OscSignal, StatusChange, StatusState};
use tokio::time::Instant;

use crate::rules::{MAX_ROWS, RuleSet, Verdict};
use crate::screen::{Screen, Tail};

/// Screen rules run at most this often per pane.
pub const EVALUATE_EVERY: Duration = Duration::from_millis(100);

/// Report numbers, shared by every pane: strictly increasing within each
/// source as the domain asks, and across watches of the same pane.
#[derive(Debug)]
pub struct Sequence(AtomicU64);

impl Sequence {
    /// Starts at `first`. Seeded from the wall clock in microseconds, a
    /// restarted app numbers above the reports of the one before.
    pub fn new(first: u64) -> Self {
        Self(AtomicU64::new(first))
    }

    pub fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed)
    }
}

/// The rule outcome last reported, so a screen that still shows the same
/// thing reports nothing more.
#[derive(Debug)]
struct Outcome {
    rule: RuleRef,
    report: ScreenReport,
}

/// A pane's screen model: the grid, the scanner of its bells and
/// notifications, and when screen rules next run. OSC 7501 is read by the
/// session's scanner; [`Self::report`] takes its changes.
///
/// Memory: the grid (see [`Screen`]) plus a [`Tail`] of at most 24 rows of
/// the pane's width.
#[derive(Debug)]
pub struct PaneScreen {
    /// The agent this pane runs, which an OSC 7501 report must name.
    agent: Box<str>,
    screen: Screen,
    osc: OscScanner,
    tail: Tail,
    sequence: Arc<Sequence>,
    /// Output, a resize or new rules since the last evaluation.
    dirty: bool,
    last_evaluated: Option<Instant>,
    reported: Option<Outcome>,
    /// Output was lost and the screen has not been read in sync since.
    lost: bool,
}

impl PaneScreen {
    /// A pane running `agent`, the id its OSC 7501 reports carry in `app`.
    pub fn new(size: TerminalSize, agent: &str, sequence: Arc<Sequence>) -> Self {
        Self {
            agent: agent.into(),
            screen: Screen::new(size),
            osc: OscScanner::new(),
            tail: Tail::default(),
            sequence,
            dirty: true,
            last_evaluated: None,
            reported: None,
            lost: false,
        }
    }

    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    fn stamp(&self, at: HostTime) -> Stamp {
        Stamp {
            seq: self.sequence.next(),
            at,
        }
    }

    /// Reads output. OSC 9, OSC 777 and BEL in one chunk come back as one
    /// weak report, however many sequences it holds. O(n) for n bytes plus
    /// the grid work the bytes ask for.
    pub fn feed(&mut self, bytes: &[u8], at: HostTime, out: &mut Vec<PaneSignal>) {
        self.take(bytes, Vec::new(), (Instant::now(), at), None, out);
    }

    /// Reads a batch of output and the status changes that came with it, as
    /// [`Self::feed`] and [`Self::report`], in the stream's order. Each change
    /// comes with the offset in `bytes` where its report ends, and the screen
    /// is read there, so what it showed goes before that change however the
    /// output was cut into batches. With changes it is read once more at the
    /// batch's last report. A batch holds at most
    /// [`tauminus_domain::osc_status::MAX_CHANGES`] + 1 reports to give, so
    /// that is the most reads, plus one. The first of these reads goes before
    /// every change when it is a prompt. The bell's report follows the
    /// changes, where a live source ignores it, unless it was printed before a
    /// `clear`.
    pub fn take(
        &mut self,
        bytes: &[u8],
        changes: Vec<(usize, StatusChange)>,
        (now, at): (Instant, HostTime),
        rules: Option<&(Arc<RuleSet>, bool)>,
        out: &mut Vec<PaneSignal>,
    ) {
        let mut found = Vec::new();
        self.osc.scan(bytes, &mut found);
        let (mut reported, mut weak, mut cleared) = (0, false, false);
        for (end, signal) in found {
            match signal {
                OscSignal::Notification(_) | OscSignal::Bell => (weak, cleared) = (true, false),
                OscSignal::Status(report) => {
                    reported = end;
                    cleared |= weak && report.state == StatusState::Clear;
                }
                OscSignal::StatusQuery => {}
            }
        }
        let mut weak = weak.then(|| PaneSignal::Evidence {
            evidence: Evidence::Weak(self.stamp(at)),
            rule: None,
        });
        let start = out.len();
        if cleared {
            out.extend(weak.take());
        }
        let last_read = (!changes.is_empty()).then_some(reported);
        let reads = changes
            .into_iter()
            .map(|(end, change)| {
                let read = matches!(change, StatusChange::Report { .. }).then_some(end);
                (read, Some(change))
            })
            .chain(last_read.map(|end| (Some(end), None)));
        let (mut drawn, mut first) = (0, true);
        for (read, change) in reads {
            if let Some(end) = read {
                let end = end.clamp(drawn, bytes.len());
                self.draw(&bytes[drawn..end]);
                drawn = end;
                if let Some(screen) = self.evaluate(now, at, rules) {
                    let prompt = matches!(
                        screen,
                        PaneSignal::Evidence {
                            evidence: Evidence::Screen(_, ScreenReport::NeedsInput(_)),
                            ..
                        }
                    );
                    // Only the first: a later one would pass an older read of
                    // the screen, which then drops it.
                    if std::mem::take(&mut first) && prompt {
                        out.insert(start, screen);
                    } else {
                        out.push(screen);
                    }
                }
            }
            if let Some(change) = change {
                self.report(vec![change], out);
            }
        }
        out.extend(weak);
        self.draw(&bytes[drawn..]);
    }

    /// A picture of the whole screen, as a restore paints it, and the status
    /// changes that came with it. The picture is the screen at its end, so
    /// it is read before any change counts: a prompt it shows is seen
    /// before a report says the agent works, and one it shows no rule's match
    /// at all has no prompt, so an earlier one is gone ([`PaneSignal::Redrawn`]).
    /// O(n) for n bytes plus the grid work they ask for.
    pub fn picture(
        &mut self,
        bytes: &[u8],
        changes: Vec<StatusChange>,
        (now, at): (Instant, HostTime),
        rules: Option<&(Arc<RuleSet>, bool)>,
        out: &mut Vec<PaneSignal>,
    ) {
        self.screen = Screen::new(self.screen.size());
        self.osc = OscScanner::new();
        self.reported = None;
        self.draw(bytes);
        out.extend(self.read(now, at, rules, true));
        self.report(changes, out);
    }

    fn draw(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.screen.feed(bytes);
            self.dirty = true;
        }
    }

    /// The ordered changes of the pane's OSC 7501 records, as the session's
    /// scanner took them: every one comes back, in order, and a loss as
    /// [`PaneSignal::ReportsLost`].
    ///
    /// A change whose `app` is missing or names another agent is dropped.
    /// Any program in the pane can write the sequence, such as a file the
    /// agent prints or a command it runs; both built-in agents send their
    /// own id. Output that copies the agent's own id still passes. A change
    /// of a restore goes between [`PaneSignal::Restore`] marks. O(n).
    pub fn report(&mut self, changes: Vec<StatusChange>, out: &mut Vec<PaneSignal>) {
        for change in changes {
            let (report, at, restored) = match change {
                StatusChange::Report {
                    report,
                    at,
                    restored,
                } => (report, at, restored),
                StatusChange::Gap => {
                    out.push(PaneSignal::ReportsLost);
                    continue;
                }
                StatusChange::StillWorking { at } => {
                    let evidence = Evidence::Osc7501(self.stamp(at), StatusState::Working);
                    out.push(PaneSignal::StillWorking(evidence));
                    continue;
                }
            };
            if report.app.as_deref() != Some(&*self.agent) {
                continue;
            }
            let evidence = Evidence::Osc7501(self.stamp(at), report.state);
            let signal = match report.question {
                Some(question) => PaneSignal::Question { evidence, question },
                None => PaneSignal::Evidence {
                    evidence,
                    rule: None,
                },
            };
            if restored {
                out.extend([
                    PaneSignal::Restore(true),
                    signal,
                    PaneSignal::Restore(false),
                ]);
            } else {
                out.push(signal);
            }
        }
    }

    /// O(rows * cols).
    pub fn resize(&mut self, size: TerminalSize) {
        self.screen.resize(size);
        self.dirty = true;
    }

    /// Output was lost before it got here. The screen starts over blank at
    /// `size`, knowing nothing of the real cursor and modes, and the rules
    /// stay quiet until [`Screen::in_sync`]: the program cleared its whole
    /// screen and set the cursor, origin mode, autowrap, insert mode and the
    /// scroll region, or sent RIS. A redraw before that could land text
    /// where the real screen does not show it and match a rule falsely.
    pub fn gap(&mut self, size: TerminalSize) {
        self.screen = Screen::after_loss(size);
        self.osc = OscScanner::new();
        self.reported = None;
        self.lost = true;
        self.dirty = true;
    }

    /// The rules changed: evaluate again even with no new output.
    pub fn rules_changed(&mut self) {
        self.dirty = true;
    }

    /// When screen rules should next run: now for the first evaluation,
    /// then at most once per [`EVALUATE_EVERY`], and only after something
    /// changed. `None` when nothing did.
    pub fn due(&self, now: Instant) -> Option<Instant> {
        if !self.dirty {
            return None;
        }
        Some(
            self.last_evaluated
                .map_or(now, |last| last + EVALUATE_EVERY),
        )
    }

    /// Runs `rules` (the set and whether it is an override) over the last
    /// rows and the title. Returns evidence when the outcome differs from
    /// the one last reported; a screen no rule matches, or an ambiguous
    /// one, returns nothing and forgets the last outcome, except that the
    /// first such read in sync after a [`Self::gap`] returns
    /// [`PaneSignal::Redrawn`]. O(rows * cols) to
    /// read the rows plus [`RuleSet::evaluate`].
    pub fn evaluate(
        &mut self,
        now: Instant,
        at: HostTime,
        rules: Option<&(Arc<RuleSet>, bool)>,
    ) -> Option<PaneSignal> {
        self.read(now, at, rules, false)
    }

    /// As [`Self::evaluate`], of a `whole` screen, as a picture the tap took
    /// all of draws it: no rule matching there also returns
    /// [`PaneSignal::Redrawn`]. Live output may have drawn only part of the
    /// screen, and an ambiguous match or no rules say nothing of a prompt.
    fn read(
        &mut self,
        now: Instant,
        at: HostTime,
        rules: Option<&(Arc<RuleSet>, bool)>,
        whole: bool,
    ) -> Option<PaneSignal> {
        self.dirty = false;
        self.last_evaluated = Some(now);
        if !self.screen.in_sync() {
            self.reported = None;
            return None;
        }
        // The first read in sync after a loss: one that matches no rule ends
        // the gap, as a match does.
        let redrawn = std::mem::take(&mut self.lost).then_some(PaneSignal::Redrawn);
        let Some((set, overridden)) = rules else {
            self.reported = None;
            return redrawn;
        };
        self.screen.tail(MAX_ROWS, &mut self.tail);
        let verdict = set.evaluate(self.screen.title(), &self.tail);
        let Verdict::Matched(rule) = verdict else {
            self.reported = None;
            let shows_none = whole && matches!(verdict, Verdict::NoMatch);
            return redrawn.or(shows_none.then_some(PaneSignal::Redrawn));
        };
        let report = rule.report();
        // A timer or typed prompt can change the matched text on every redraw.
        // Only a different rule or report confirms a new screen outcome.
        if self.reported.as_ref().is_some_and(|previous| {
            previous.report == report
                && previous.rule.agent == set.agent()
                && previous.rule.version == set.version()
                && previous.rule.rule == rule.name()
                && previous.rule.overridden == *overridden
        }) {
            return redrawn;
        }
        let matched = RuleRef {
            agent: set.agent().to_owned(),
            version: set.version(),
            rule: rule.name().to_owned(),
            evidence: rule.matched_text(self.screen.title(), &self.tail),
            overridden: *overridden,
        };
        self.reported = Some(Outcome {
            rule: matched.clone(),
            report,
        });
        Some(PaneSignal::Evidence {
            evidence: Evidence::Screen(self.stamp(at), report),
            rule: Some(matched),
        })
    }
}

#[cfg(test)]
mod tests;

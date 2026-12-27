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
    /// [`Self::feed`] and [`Self::report`], in the stream's order: with
    /// changes to give, the screen is looked at as it stood at the batch's
    /// last report, so a prompt printed before a report is seen before the
    /// report counts. Anything else the screen began to show after the first
    /// report goes among the changes (see [`place`]). The bell's report
    /// follows the changes, where a live source ignores it, unless it was
    /// printed before a `clear`.
    pub fn take(
        &mut self,
        bytes: &[u8],
        changes: Vec<StatusChange>,
        (now, at): (Instant, HostTime),
        rules: Option<&(Arc<RuleSet>, bool)>,
        out: &mut Vec<PaneSignal>,
    ) {
        let mut found = Vec::new();
        self.osc.scan(bytes, &mut found);
        let (mut first, mut reported, mut weak, mut cleared) = (None, 0, false, false);
        for (end, signal) in found {
            match signal {
                OscSignal::Notification(_) | OscSignal::Bell => (weak, cleared) = (true, false),
                OscSignal::Status(report) => {
                    first.get_or_insert(end);
                    reported = end;
                    cleared |= weak && report.state == StatusState::Clear;
                }
                OscSignal::StatusQuery => {}
            }
        }
        let first = first.unwrap_or(0);
        self.draw(&bytes[..first]);
        let shown = (first < reported && !changes.is_empty())
            .then(|| self.shows(rules))
            .flatten();
        self.draw(&bytes[first..reported]);
        let mut screen = (!changes.is_empty())
            .then(|| self.evaluate(now, at, rules))
            .flatten();
        // A prompt goes first wherever it was printed, and so does what the
        // screen showed before the first report.
        let between = first < reported
            && matches!(
                screen,
                Some(PaneSignal::Evidence { evidence: Evidence::Screen(_, report), .. })
                    if !matches!(report, ScreenReport::NeedsInput(_)) && shown != Some(report)
            );
        if !between {
            out.extend(screen.take());
        }
        let mut weak = weak.then(|| PaneSignal::Evidence {
            evidence: Evidence::Weak(self.stamp(at)),
            rule: None,
        });
        if cleared {
            out.extend(weak.take());
        }
        let start = out.len();
        self.report(changes, out);
        if let Some(screen) = screen {
            place(screen, start, out);
        }
        out.extend(weak);
        self.draw(&bytes[reported..]);
    }

    /// What the rules say of the screen now, with nothing kept or reported.
    /// O(rows * cols) plus [`RuleSet::evaluate`].
    fn shows(&mut self, rules: Option<&(Arc<RuleSet>, bool)>) -> Option<ScreenReport> {
        let (set, _) = rules.filter(|_| self.screen.in_sync())?;
        self.screen.tail(MAX_ROWS, &mut self.tail);
        match set.evaluate(self.screen.title(), &self.tail) {
            Verdict::Matched(rule) => Some(rule.report()),
            Verdict::NoMatch | Verdict::Ambiguous => None,
        }
    }

    /// A picture of the whole screen, as a restore paints it, and the status
    /// changes that came with it. The picture is the screen at its end, so
    /// it is read before any change counts: a prompt it shows is seen
    /// before a report says the agent works. O(n) for n bytes plus the grid
    /// work they ask for.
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
        out.extend(self.evaluate(now, at, rules));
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
    /// own id. Output that copies the agent's own id still passes. O(n).
    pub fn report(&mut self, changes: Vec<StatusChange>, out: &mut Vec<PaneSignal>) {
        for change in changes {
            let (report, at) = match change {
                StatusChange::Report { report, at } => (report, at),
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
            out.push(match report.question {
                Some(question) => PaneSignal::Question { evidence, question },
                None => PaneSignal::Evidence {
                    evidence,
                    rule: None,
                },
            });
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
        let Verdict::Matched(rule) = set.evaluate(self.screen.title(), &self.tail) else {
            self.reported = None;
            return redrawn;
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

/// Puts `screen`, printed after a batch's first report and before its last,
/// among the changes `out` holds from `start`: before the last one, so a
/// `clear` printed after the text still releases it. A change that is alone
/// and no `clear` comes from a report printed before the text.
fn place(screen: PaneSignal, start: usize, out: &mut Vec<PaneSignal>) {
    let clear = matches!(
        out[start..].last(),
        Some(PaneSignal::Evidence {
            evidence: Evidence::Osc7501(_, StatusState::Clear),
            ..
        })
    );
    let before_last = out.len() - start > 1 || clear;
    out.insert(out.len() - usize::from(before_last), screen);
}

#[cfg(test)]
mod tests;

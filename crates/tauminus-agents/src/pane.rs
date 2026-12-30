// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! One agent pane's screen and what it shows, with no I/O: the worker in
//! [`crate::tap`] feeds it and asks when to evaluate.

use std::hash::{BuildHasher as _, BuildHasherDefault, DefaultHasher};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tauminus_app::ports::{PaneSignal, RuleRef, ScreenCheckpoint};
use tauminus_domain::TerminalSize;
use tauminus_domain::agent_status::{Evidence, HostTime, ScreenReport, Stamp};
use tauminus_domain::osc_status::{OscScanner, OscSignal, StatusChange, StatusState};
use tokio::time::Instant;

use crate::rules::{Input, RuleSet};
use crate::screen::Screen;

/// Screen rules run at most this often per pane, but for the waits below.
pub const EVALUATE_EVERY: Duration = Duration::from_millis(100);
/// Idle needs the same rule to match for this long (ADR 0037): a redraw can
/// show an idle screen for a moment.
pub const IDLE_AFTER: Duration = Duration::from_millis(300);
/// No rule matching for this long means Idle, for a CLI typed by hand only.
pub const SILENCE_AFTER: Duration = Duration::from_secs(3);
/// The rule name a report of that silence carries.
pub const NO_MATCH: &str = "no-rule-matched";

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
    /// No rule matched for [`SILENCE_AFTER`].
    silence: bool,
}

impl Outcome {
    fn is(&self, report: ScreenReport, set: &RuleSet, rule: &str, overridden: bool) -> bool {
        self.report == report
            && self.rule.agent == set.agent()
            && self.rule.version == set.version()
            && self.rule.rule == rule
            && self.rule.overridden == overridden
    }
}

/// A pane's screen model: the grid, the scanner of its bells and
/// notifications, and when screen rules next run. OSC 7501 is read by the
/// session's scanner; [`Self::report`] takes its changes.
///
/// Memory: the grid (see [`Screen`]) plus the text of its rows that the
/// rules last read.
#[derive(Debug)]
pub struct PaneScreen {
    /// The agent this pane runs, which an OSC 7501 report must name.
    agent: Box<str>,
    screen: Screen,
    osc: OscScanner,
    /// The rows the rules last read, kept so they reuse its buffer.
    content: String,
    sequence: Arc<Sequence>,
    /// Output, a resize or new rules since the last evaluation.
    dirty: bool,
    last_evaluated: Option<Instant>,
    reported: Option<Outcome>,
    /// `Some(false)` once rules have run here, `Some(true)` once their word
    /// was taken back.
    withdrawn: Option<bool>,
    /// The Idle rule that matches, the set it is of and since when, while it
    /// waits out [`IDLE_AFTER`].
    idle: Option<(Arc<RuleSet>, Box<str>, Instant)>,
    /// A CLI typed by hand: no rule matching for long means Idle.
    typed_by_hand: bool,
    /// The question last asked, until the rules report something else.
    asked: Option<u64>,
    /// A question not yet taken as `asked`, and since when it shows.
    asking: Option<(u64, Instant)>,
    /// Since when no rule has matched, on a CLI typed by hand.
    silent: Option<Instant>,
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
            content: String::new(),
            sequence,
            dirty: true,
            last_evaluated: None,
            reported: None,
            lost: false,
            withdrawn: None,
            idle: None,
            typed_by_hand: false,
            asked: None,
            asking: None,
            silent: None,
        }
    }

    /// The pane of a CLI typed by hand (ADR 0051), where silence means Idle.
    /// An agent started from the app never does: silence proves nothing for
    /// its send gate.
    pub fn typed_by_hand(size: TerminalSize, agent: &str, sequence: Arc<Sequence>) -> Self {
        Self {
            typed_by_hand: true,
            ..Self::new(size, agent, sequence)
        }
    }

    pub fn screen(&self) -> &Screen {
        &self.screen
    }

    /// Starts from `from`, the screen as the session had it. No report or
    /// notification in it is read. O(n) for n bytes of it.
    pub fn load(&mut self, from: &ScreenCheckpoint) {
        self.screen = Screen::new(from.size);
        self.screen.feed(&from.contents);
        self.screen.set_said(&from.title, &from.progress);
        self.forget();
        self.dirty = true;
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
    /// every change when it is a prompt or takes back what the rules said. The
    /// bell's report follows the changes, where a live source ignores it,
    /// unless it was printed before a `clear`.
    pub fn take(
        &mut self,
        bytes: &[u8],
        changes: Vec<(usize, StatusChange)>,
        (now, at): (Instant, HostTime),
        rules: Option<&(Arc<RuleSet>, bool)>,
        out: &mut Vec<PaneSignal>,
    ) {
        // The session's records hold what a CLI typed by hand reports, and
        // its bells are no evidence (ADR 0051): the screen alone is read.
        if self.typed_by_hand {
            self.draw(bytes);
            return;
        }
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
                    // A prompt, or the rules taking back what they said.
                    let prompt = matches!(
                        screen,
                        PaneSignal::AnotherQuestion { .. }
                            | PaneSignal::Evidence {
                                evidence: Evidence::Screen(
                                    _,
                                    ScreenReport::NeedsInput(_) | ScreenReport::Withdrawn
                                ),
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
        self.forget();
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
        // The CLI can cut the same question differently at another size.
        self.asked = None;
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
        self.forget();
        self.lost = true;
        self.dirty = true;
    }

    /// The rules changed: evaluate again even with no new output.
    pub fn rules_changed(&mut self) {
        self.dirty = true;
    }

    fn forget(&mut self) {
        self.reported = None;
        self.idle = None;
        self.silent = None;
    }

    /// When screen rules should next run: now for the first evaluation,
    /// then at most once per [`EVALUATE_EVERY`] after something changed, and
    /// when an Idle or a silence has waited long enough. `None` when there is
    /// nothing to do.
    pub fn due(&self, now: Instant) -> Option<Instant> {
        let changed = self.dirty.then(|| {
            self.last_evaluated
                .map_or(now, |last| last + EVALUATE_EVERY)
        });
        let idle = self.idle.as_ref().map(|&(.., since)| since + IDLE_AFTER);
        // Told once: the next match starts the wait over.
        let told = self.reported.as_ref().is_some_and(|last| last.silence);
        let silent = self
            .silent
            .filter(|_| !told)
            .map(|since| since + SILENCE_AFTER);
        let asking = self.asking.map(|(_, since)| since + IDLE_AFTER);
        [changed, idle, silent, asking].into_iter().flatten().min()
    }

    /// Runs `rules` (the set and whether it is an override) over the screen,
    /// the title and the progress report. Returns evidence when the outcome
    /// differs from the one last reported:
    ///
    /// - Working and Needs input at once, Idle once the same rule of the same
    ///   set has matched for [`IDLE_AFTER`];
    /// - for a CLI typed by hand, Idle after [`SILENCE_AFTER`] in which no
    ///   rule matched.
    ///
    /// The same rule with another question in its box, still there after
    /// [`IDLE_AFTER`], returns [`PaneSignal::AnotherQuestion`].
    ///
    /// A screen no rule matches forgets the last outcome, and one a rule only
    /// holds keeps it. A screen that is not whole, or no rules at all, stop
    /// both waits. Rules turned off also report [`ScreenReport::Withdrawn`],
    /// once. After a [`Self::gap`] the first read in sync that no rule matches
    /// returns [`PaneSignal::Redrawn`]; a rule that only holds does not, since
    /// it does not say what is on the screen. O(rows * cols) to read the rows
    /// plus [`RuleSet::evaluate`].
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
    /// screen, and a rule that only holds or no rules say nothing of a prompt.
    fn read(
        &mut self,
        now: Instant,
        at: HostTime,
        rules: Option<&(Arc<RuleSet>, bool)>,
        whole: bool,
    ) -> Option<PaneSignal> {
        self.dirty = false;
        self.last_evaluated = Some(now);
        let asking = self.asking.take();
        let off = rules.is_some_and(|(set, _)| set.rules().is_empty());
        let Some((set, overridden)) = rules.filter(|_| !off) else {
            self.forget();
            return self.withdraw(at, off).or_else(|| self.redrawn());
        };
        self.withdrawn = Some(false);
        if !self.screen.in_sync() {
            self.forget();
            return None;
        }
        self.screen.content(&mut self.content);
        let input = Input {
            screen: &self.content,
            title: self.screen.title(),
            progress: self.screen.progress(),
        };
        let Some(rule) = set.evaluate(input) else {
            self.idle = None;
            let signal = self.no_match(now, at, set, *overridden);
            return signal.or(whole.then_some(PaneSignal::Redrawn));
        };
        self.silent = None;
        let idle = self.idle.take();
        let report = rule.report()?;
        if self
            .reported
            .as_ref()
            .is_some_and(|last| last.is(report, set, rule.name(), *overridden))
        {
            // A timer or typed prompt can change the matched text on every
            // redraw. Only a different rule, report or question is new.
            return self.another_question(asking, now, at, report);
        }
        if report == ScreenReport::Idle {
            // Another set's rule of the same name starts its own wait.
            let since = idle
                .filter(|(held, name, _)| Arc::ptr_eq(held, set) && **name == *rule.name())
                .map_or(now, |(.., since)| since);
            if now < since + IDLE_AFTER {
                self.idle = Some((Arc::clone(set), rule.name().into(), since));
                return None;
            }
        }
        let signal = self.tell(at, report, set, rule.name(), *overridden, false);
        if matches!(report, ScreenReport::NeedsInput(_)) {
            self.asking = question(&self.content).map(|question| (question, now));
        } else {
            self.asked = None;
        }
        Some(signal)
    }

    /// A box drawn in parts shows half a question, so one counts only once it
    /// has stayed for [`IDLE_AFTER`].
    fn another_question(
        &mut self,
        asking: Option<(u64, Instant)>,
        now: Instant,
        at: HostTime,
        report: ScreenReport,
    ) -> Option<PaneSignal> {
        if !matches!(report, ScreenReport::NeedsInput(_)) {
            return None;
        }
        let question = question(&self.content).filter(|&new| self.asked != Some(new))?;
        let since = asking
            .filter(|&(held, _)| held == question)
            .map_or(now, |(_, since)| since);
        if now < since + IDLE_AFTER {
            self.asking = Some((question, since));
            return None;
        }
        self.asked.replace(question)?;
        Some(PaneSignal::AnotherQuestion {
            evidence: Evidence::Screen(self.stamp(at), report),
            rule: self.reported.as_ref()?.rule.clone(),
        })
    }

    /// Takes back what the rules said, which may be an earlier reader's: also
    /// with nothing reported here when they are `off`. An agent that never
    /// had rules has nothing to take back.
    fn withdraw(&mut self, at: HostTime, off: bool) -> Option<PaneSignal> {
        if self.withdrawn == Some(true) || (!off && self.withdrawn.is_none()) {
            return None;
        }
        self.withdrawn = Some(true);
        // It does not end a gap: the next evaluation does.
        self.dirty = self.lost;
        Some(PaneSignal::Evidence {
            evidence: Evidence::Screen(self.stamp(at), ScreenReport::Withdrawn),
            rule: None,
        })
    }

    /// The end of a gap, once the screen is whole.
    fn redrawn(&mut self) -> Option<PaneSignal> {
        let ends = self.lost && self.screen.in_sync();
        self.lost &= !ends;
        ends.then_some(PaneSignal::Redrawn)
    }

    /// Nothing matches. Output keeps a silence going: only a match ends it.
    fn no_match(
        &mut self,
        now: Instant,
        at: HostTime,
        set: &RuleSet,
        overridden: bool,
    ) -> Option<PaneSignal> {
        if !self.typed_by_hand {
            self.reported = None;
            return self.redrawn();
        }
        let since = *self.silent.get_or_insert(now);
        if self.reported.as_ref().is_some_and(|last| last.silence) {
            return None;
        }
        self.reported = None;
        if now < since + SILENCE_AFTER {
            return None;
        }
        self.asked = None;
        Some(self.tell(at, ScreenReport::Idle, set, NO_MATCH, overridden, true))
    }

    fn tell(
        &mut self,
        at: HostTime,
        report: ScreenReport,
        set: &RuleSet,
        rule: &str,
        overridden: bool,
        silence: bool,
    ) -> PaneSignal {
        let rule = RuleRef {
            agent: set.agent().to_owned(),
            version: set.version().to_owned(),
            rule: rule.to_owned(),
            overridden,
        };
        self.lost = false;
        self.reported = Some(Outcome {
            rule: rule.clone(),
            report,
            silence,
        });
        PaneSignal::Evidence {
            evidence: Evidence::Screen(self.stamp(at), report),
            rule: Some(rule),
        }
    }
}

/// A fingerprint of the question in the last box with a marked or numbered
/// answer: the text above its answers, so neither the selection, nor what is
/// outside the box, nor a wrap between words changes it. `None` without such
/// a box.
pub(crate) fn question(screen: &str) -> Option<u64> {
    fn inner(line: &str) -> &str {
        line.trim().trim_matches(['│', '┃']).trim()
    }

    let bordered = |line: &str| line.trim_start().starts_with(['│', '┃']);
    let lines: Vec<&str> = screen.lines().collect();
    let last = lines
        .iter()
        .rposition(|line| bordered(line) && marked_answer(inner(line)))?;
    let top = lines[..last]
        .iter()
        .rposition(|line| !bordered(line))
        .map_or(0, |edge| edge + 1);
    let text: Vec<&str> = lines[top..=last].iter().map(|line| inner(line)).collect();
    let mut end = text.iter().position(|line| marked_answer(line))?;
    // Without numbers, only the selected answer is marked.
    while end > 0 && answer(text[end - 1]) && !text[end - 1].ends_with('?') {
        end -= 1;
    }
    let text = text[..end].join(" ");
    (!text.trim().is_empty()).then(|| BuildHasherDefault::<DefaultHasher>::default().hash_one(text))
}

fn marked_answer(line: &str) -> bool {
    let rest = line.trim_start_matches(['❯', '›', '>', '●']).trim_start();
    let digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let unnumbered = digits
        .strip_prefix('.')
        .filter(|_| digits.len() < rest.len())
        .unwrap_or(rest);
    unnumbered.len() < line.len() && answer(unnumbered.trim_start())
}

fn answer(line: &str) -> bool {
    let line = line.to_lowercase();
    ["yes", "no", "allow", "deny"]
        .iter()
        .filter_map(|word| line.strip_prefix(word))
        .any(|rest| !rest.starts_with(char::is_alphanumeric))
}

#[cfg(test)]
mod tests;

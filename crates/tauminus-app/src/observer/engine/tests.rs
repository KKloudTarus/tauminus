// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::HashMap;

use tauminus_domain::{HostRef, SessionId};

use super::*;
use crate::observer::fake::{identity, in_pane, local};
use crate::observer::{DetectorClaim, ObservationHub, Observations, ObserverMode, PaneAttach};
use crate::ports::{CliId, ObserverCapability, ReadFailure, Unavailable};

const CLAUDE: u32 = 10;
const CODEX: u32 = 20;

fn sid(n: u64) -> SessionId {
    SessionId::new(n)
}

fn agent(cli: &str, pid: u32) -> ForegroundRead {
    ForegroundRead::Candidate(Candidate {
        cli: CliId::new(cli).unwrap(),
        process: identity(pid),
    })
}

/// What a read of a session's root finds at a time.
type World = Box<dyn Fn(SessionId, u64) -> ForegroundRead>;

/// A deterministic observer loop: evidence, reads with delays, exit waits.
struct Sim {
    hub: ObservationHub,
    tracker: RunTracker,
    world: World,
    /// How long a read that starts at a time takes.
    delay: Box<dyn Fn(u64) -> u64>,
    in_flight: Vec<(u64, Probe, ForegroundRead)>,
    watches: HashMap<SessionId, (RunGeneration, ProcessIdentity)>,
    /// How many exit registrations still to fail, as an unavailable wait.
    failing_watches: usize,
    /// Reads made, by session and time.
    reads: Vec<(SessionId, u64)>,
    now: u64,
}

impl Sim {
    fn new(world: World) -> Self {
        let hub = ObservationHub::new(ObserverMode::Passive);
        assert!(hub.register_backend(HostRef::Local, ObserverCapability::Supported));
        Self {
            hub,
            tracker: RunTracker::new(),
            world,
            delay: Box::new(|_| 10),
            in_flight: Vec::new(),
            watches: HashMap::new(),
            failing_watches: 0,
            reads: Vec::new(),
            now: 0,
        }
    }

    fn attach(&mut self, attach: PaneAttach, interactive: bool) {
        let session = attach.binding.session;
        let root = attach.root.unwrap();
        let DetectorClaim::Observer { generation } = self.hub.claim(attach) else {
            panic!("not the observer's");
        };
        self.tracker.track(session, root, generation);
        self.tracker
            .evidence(session, Evidence::Attach { interactive }, self.now);
    }

    fn evidence(&mut self, session: u64, evidence: Evidence) {
        self.tracker.evidence(sid(session), evidence, self.now);
    }

    fn act(&mut self, actions: Vec<Action>) {
        let mut queue: std::collections::VecDeque<Action> = actions.into();
        while let Some(action) = queue.pop_front() {
            match action {
                Action::WatchExit {
                    session,
                    generation,
                    process,
                } if self.failing_watches > 0 => {
                    self.failing_watches -= 1;
                    let (tracker, now) = (&mut self.tracker, self.now);
                    let more = self.hub.batch(|b| {
                        tracker.watch_failed(
                            b,
                            session,
                            generation,
                            process,
                            ExitWatchError::Unavailable(Unavailable::AccessDenied),
                            now,
                        )
                    });
                    queue.extend(more);
                }
                Action::WatchExit {
                    session,
                    generation,
                    process,
                } => {
                    self.watches.insert(session, (generation, process));
                }
                Action::DropWatch { session } => {
                    self.watches.remove(&session);
                }
            }
        }
    }

    /// Advances the clock to `until`, a millisecond at a time. Reads leave
    /// only once [`RunTracker::next_due`] is reached, as the caller's timer
    /// would send them.
    fn run(&mut self, until: u64) {
        while self.now < until {
            self.now += 1;
            let now = self.now;
            let (done, rest): (Vec<_>, Vec<_>) =
                self.in_flight.drain(..).partition(|(at, _, _)| *at <= now);
            self.in_flight = rest;
            for (_, probe, read) in done {
                let tracker = &mut self.tracker;
                let actions = self.hub.batch(|b| tracker.apply(b, probe, read, now));
                self.act(actions);
            }
            if self.tracker.next_due().is_none_or(|due| due > now) {
                continue;
            }
            for probe in self.tracker.due(now) {
                let read = (self.world)(probe.session, now);
                self.reads.push((probe.session, now));
                self.in_flight.push((now + (self.delay)(now), probe, read));
            }
        }
    }

    /// The process exits; its wait fires if one is registered.
    fn exit(&mut self, session: u64, pid: u32) {
        let Some(&(generation, process)) = self.watches.get(&sid(session)) else {
            return;
        };
        if process != identity(pid) {
            return;
        }
        let tracker = &mut self.tracker;
        let actions = self
            .hub
            .batch(|b| tracker.exited(b, sid(session), generation, process));
        self.act(actions);
    }

    /// The agent the pane shows, and whether it is stale.
    fn shown(&self, session: u64) -> Option<(String, bool)> {
        self.hub
            .snapshot()
            .rows
            .into_iter()
            .find(|row| row.session == sid(session))
            .map(|row| (row.status.cli.as_str().to_owned(), row.status.stale))
    }

    fn agent(&self, session: u64) -> Option<String> {
        self.shown(session).map(|(cli, _)| cli)
    }
}

/// A shell that runs `cli` as `pid` from `from` on, idle before.
fn starts(cli: &'static str, pid: u32, from: u64) -> World {
    Box::new(move |_, at| {
        if at >= from {
            agent(cli, pid)
        } else {
            ForegroundRead::NoForeground
        }
    })
}

#[test]
fn a_slow_start_binds_after_an_idle_first_read() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 1200));
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(1000);
    assert_eq!(sim.agent(1), None);
    sim.run(4000);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));
    // Bound: reading stops, and the exit wait is registered.
    let reads = sim.reads.len();
    sim.run(9000);
    assert_eq!(sim.reads.len(), reads);
    assert_eq!(sim.watches[&sid(1)].1, identity(CLAUDE));
}

#[test]
fn the_window_reads_at_the_planned_probes_and_then_stops() {
    let mut sim = Sim::new(Box::new(|_, _| ForegroundRead::NoForeground));
    sim.attach(local(1), false);
    sim.run(5000);
    let reads: Vec<u64> = sim.reads.iter().map(|(_, at)| *at).collect();
    assert_eq!(reads, PROBES_MS);
    assert!(!sim.tracker.reading(sid(1)));
    // An idle prompt is never polled.
    sim.run(20_000);
    assert_eq!(sim.reads.len(), 4);
}

#[test]
fn an_identity_read_once_or_without_interactive_evidence_never_binds() {
    // Seen once: the confirmation finds the shell idle again.
    let mut sim = Sim::new(Box::new(|_, at| {
        if (200..400).contains(&at) {
            agent("codex", CODEX)
        } else {
            ForegroundRead::NoForeground
        }
    }));
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(5000);
    assert_eq!(sim.agent(1), None);

    // Seen throughout, with only inherited modes: no interactive evidence.
    let mut sim = Sim::new(starts("codex", CODEX, 0));
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: false });
    sim.run(5000);
    assert_eq!(sim.agent(1), None);
    // A fresh mode edge later supplies it.
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(6000);
    assert_eq!(sim.agent(1).as_deref(), Some("codex"));
}

#[test]
fn the_two_samples_are_at_least_300_ms_apart() {
    let mut sim = Sim::new(starts("codex", CODEX, 0));
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    // The mode edge read at ~150 ms and the confirmation 350 ms later.
    sim.run(400);
    assert_eq!(sim.agent(1), None);
    sim.run(700);
    assert_eq!(sim.agent(1).as_deref(), Some("codex"));
}

#[test]
fn attach_binds_on_trusted_mode_state_and_a_verified_identity() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.attach(local(1), true);
    sim.run(3000);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));

    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.attach(local(1), false);
    sim.run(9000);
    assert_eq!(sim.agent(1), None);
}

#[test]
fn a_failed_read_keeps_the_run_stale_retries_and_comes_back_fresh() {
    let mut sim = Sim::new(Box::new(|_, at| {
        if (3500..4500).contains(&at) {
            ForegroundRead::Failed(ReadFailure::Snapshot)
        } else {
            agent("claude-code", CLAUDE)
        }
    }));
    sim.attach(local(1), true);
    sim.run(3400);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));
    // The trace's second submit, to the fresh run: one check read.
    sim.evidence(1, Evidence::Submit);
    sim.run(4300);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
    sim.run(9000);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));
}

#[test]
fn failures_retry_at_250_1000_and_3000_ms_then_wait_for_evidence() {
    let mut sim = Sim::new(Box::new(|_, _| {
        ForegroundRead::Unavailable(Unavailable::AccessDenied)
    }));
    sim.attach(local(1), false);
    sim.run(20_000);
    let reads: Vec<u64> = sim.reads.iter().map(|(_, at)| *at).collect();
    // The window's four probes, and a retry 250, 1000 and 3000 ms after the
    // first three failures were applied (at 160, 420 and 560); after three,
    // only fresh evidence reads again.
    assert_eq!(reads, [150, 410, 550, 1300, 1420, 2000, 3560]);
    sim.run(40_000);
    assert_eq!(sim.reads.len(), 7);
}

#[test]
fn a_read_that_resolves_after_a_reset_changes_nothing() {
    let mut sim = Sim::new(starts("codex", CODEX, 300));
    sim.delay = Box::new(|at| if (850..1050).contains(&at) { 1000 } else { 10 });
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(1500);
    // The confirmation, issued 350 ms after the first sample was applied
    // at 560, is still in flight.
    assert_eq!(sim.reads.last(), Some(&(sid(1), 910)));
    assert_eq!(sim.in_flight.len(), 1);
    assert_eq!(sim.agent(1), None);
    // The session ends: the attach path ends it in the hub, and the
    // tracker forgets it.
    sim.hub.batch(|b| b.end(sid(1)));
    let actions = sim.tracker.forget(sid(1));
    sim.act(actions);
    sim.run(6000);
    assert_eq!(sim.hub.snapshot().rows, []);
}

#[test]
fn a_slow_read_of_a_replaced_session_never_shows_its_agent() {
    // The old shell runs Claude; the new one starts Codex at 2800 ms.
    let mut sim = Sim::new(Box::new(|session, at| {
        if session == sid(1) {
            if at >= 200 {
                agent("claude-code", CLAUDE)
            } else {
                ForegroundRead::NoForeground
            }
        } else if at >= 2800 {
            agent("codex", CODEX)
        } else {
            ForegroundRead::NoForeground
        }
    }));
    sim.delay = Box::new(|at| if (550..950).contains(&at) { 1600 } else { 10 });
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(1000);
    // Replacement: a new session and shell take the pane.
    sim.hub.batch(|b| b.end(sid(1)));
    let actions = sim.tracker.forget(sid(1));
    sim.act(actions);
    sim.attach(local(2), false);
    sim.run(1200);
    sim.evidence(2, Evidence::Submit);
    sim.run(2300);
    assert_eq!(sim.hub.snapshot().rows, []);
    sim.run(2600);
    assert_eq!(sim.hub.snapshot().rows, []);
    sim.evidence(2, Evidence::ModeEdge { fresh: true });
    sim.run(6000);
    assert_eq!(sim.agent(2).as_deref(), Some("codex"));
    assert_eq!(sim.agent(1), None);
}

#[test]
fn a_reconnect_keeps_the_run_stale_until_a_read_verifies_it() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.attach(in_pane(1, 7), true);
    sim.run(1900);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));
    // The link drops at 2000: the end path tells the tracker, which marks
    // the run stale in both places and holds it for the rebind.
    sim.run(2000);
    let tracker = &mut sim.tracker;
    let actions = sim.hub.batch(|b| tracker.disconnected(b, sid(1)));
    sim.act(actions);
    sim.run(3000);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
    sim.run(4000);
    let rebound = sim.hub.batch(|b| b.rebind(sid(1), in_pane(2, 7))).unwrap();
    let now = sim.now;
    let actions = sim
        .tracker
        .rebind(sid(1), sid(2), ProbeRoot::new(2), rebound, now);
    sim.act(actions);
    assert!(rebound.kept);
    assert_eq!(sim.shown(2), Some(("claude-code".into(), true)));
    sim.run(7100);
    assert_eq!(sim.shown(2), Some(("claude-code".into(), false)));
    assert_eq!(sim.watches[&sid(2)], (rebound.generation, identity(CLAUDE)));
}

#[test]
fn a_to_b_in_one_shell_replaces_the_run_through_its_exit() {
    let mut sim = Sim::new(Box::new(|_, at| match at {
        200..5000 => agent("claude-code", CLAUDE),
        10_300.. => agent("codex", CODEX),
        _ => ForegroundRead::NoForeground,
    }));
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(4000);
    let first = sim.hub.snapshot().rows[0].id;
    sim.run(5000);
    sim.exit(1, CLAUDE);
    sim.run(8100);
    assert_eq!(sim.agent(1), None);
    sim.run(9000);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(12_100);
    let rows = sim.hub.snapshot().rows;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].status.cli.as_str(), "codex");
    assert_ne!(rows[0].id, first);
}

#[test]
fn another_identity_in_front_ends_the_run_and_binds_the_new_one() {
    let mut sim = Sim::new(Box::new(|_, at| {
        if at < 3000 {
            agent("claude-code", CLAUDE)
        } else {
            agent("codex", CODEX)
        }
    }));
    sim.attach(local(1), true);
    sim.run(2500);
    assert_eq!(sim.agent(1).as_deref(), Some("claude-code"));
    // The exit wait was lost; a read on new evidence finds another process.
    sim.watches.clear();
    sim.run(3100);
    sim.evidence(1, Evidence::CommandStart);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(6000);
    assert_eq!(sim.agent(1).as_deref(), Some("codex"));
    assert_eq!(sim.watches[&sid(1)].1, identity(CODEX));
}

#[test]
fn a_stopped_job_stays_stale_and_fg_verifies_the_same_run() {
    let mut sim = Sim::new(Box::new(|_, at| match at {
        3000..9000 => ForegroundRead::Unavailable(Unavailable::Suspended),
        _ => agent("claude-code", CLAUDE),
    }));
    sim.attach(local(1), true);
    sim.run(2900);
    let id = sim.hub.snapshot().rows[0].id;
    // Ctrl+Z, then the shell prompt prints its boundary.
    sim.evidence(1, Evidence::PromptReturn);
    sim.run(9900);
    // The window and its retries are spent while the job is stopped.
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
    assert!(!sim.tracker.reading(sid(1)));
    assert_eq!(sim.tracker.next_due(), None);
    // fg and Enter: the stale run is checked again.
    sim.run(10_000);
    sim.evidence(1, Evidence::Submit);
    sim.run(13_000);
    let rows = sim.hub.snapshot().rows;
    assert_eq!((rows[0].id, rows[0].status.stale), (id, false));
}

#[test]
fn a_verified_prompt_return_ends_the_run() {
    let mut sim = Sim::new(Box::new(|_, at| {
        if at < 3000 {
            agent("codex", CODEX)
        } else {
            ForegroundRead::NoForeground
        }
    }));
    sim.attach(local(1), true);
    sim.run(2500);
    assert_eq!(sim.agent(1).as_deref(), Some("codex"));
    sim.run(3100);
    sim.evidence(1, Evidence::PromptReturn);
    sim.run(4000);
    assert_eq!(sim.agent(1), None);
    assert!(sim.watches.is_empty());
}

#[test]
fn enter_in_a_tui_makes_one_check_read_and_never_restarts_the_window() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.attach(local(1), true);
    sim.run(3000);
    let reads = sim.reads.len();
    for _ in 0..50 {
        sim.evidence(1, Evidence::Submit);
        sim.evidence(1, Evidence::ModeEdge { fresh: true });
        let next = sim.now + 7;
        sim.run(next);
    }
    sim.run(4999);
    // The burst lasts 350 ms: one check read for all 50, no window.
    assert_eq!(sim.reads.len(), reads + 1);
    assert_eq!(sim.reads[reads].1, 3150);
    assert!(!sim.tracker.reading(sid(1)));
    // A submit just under 2 s after the check that began at 3000 makes
    // none; one at 2 s makes the next.
    sim.evidence(1, Evidence::Submit);
    sim.run(5000);
    sim.evidence(1, Evidence::Submit);
    sim.run(9000);
    assert_eq!(sim.reads.len(), reads + 2);
    assert_eq!(sim.reads[reads + 1].1, 5150);
}

#[test]
fn a_burst_of_submits_before_binding_keeps_one_window() {
    let mut sim = Sim::new(Box::new(|_, _| ForegroundRead::NoForeground));
    sim.attach(local(1), false);
    sim.run(3000);
    for _ in 0..40 {
        sim.evidence(1, Evidence::Submit);
        let next = sim.now + 20;
        sim.run(next);
    }
    sim.run(10_000);
    let reads: Vec<u64> = sim.reads[4..].iter().map(|(_, at)| *at).collect();
    // One window from the first submit at 3000 ms, then one from the last
    // at 3780 once that window's last probe left at 5000: its probes at
    // 3930 and 4330 are past, leaving 5080 and 5780. No window has more
    // than its four planned probes.
    assert_eq!(reads, [3150, 3550, 4300, 5000, 5080, 5780]);
}

#[test]
fn the_same_cli_in_two_panes_makes_two_runs_read_in_one_batch() {
    let mut sim = Sim::new(Box::new(|session, _| {
        if session == sid(1) {
            agent("codex", CODEX)
        } else {
            agent("codex", CODEX + 1)
        }
    }));
    sim.attach(local(1), true);
    sim.attach(local(2), true);
    sim.run(3000);
    let rows = sim.hub.snapshot().rows;
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0].id, rows[1].id);
    // Both panes' reads left together each time.
    let at = |s: u64| -> Vec<u64> {
        sim.reads
            .iter()
            .filter(|(x, _)| *x == sid(s))
            .map(|(_, t)| *t)
            .collect()
    };
    assert_eq!(at(1), at(2));
}

#[test]
fn a_stale_exit_callback_or_watch_failure_changes_nothing() {
    let mut sim = Sim::new(starts("codex", CODEX, 0));
    sim.attach(local(1), true);
    sim.run(3000);
    let old = sim.tracker.generation(sid(1)).unwrap();
    // A reset moves the pane on; the run is gone.
    let tracker = &mut sim.tracker;
    let actions = sim.hub.batch(|b| tracker.reset(b, sid(1)));
    sim.act(actions);
    let next = sim.tracker.generation(sid(1)).unwrap();
    let tracker = &mut sim.tracker;
    let late = sim
        .hub
        .batch(|b| tracker.exited(b, sid(1), old, identity(CODEX)));
    assert_eq!(late, []);
    let tracker = &mut sim.tracker;
    let failed = sim.hub.batch(|b| {
        tracker.watch_failed(
            b,
            sid(1),
            old,
            identity(CODEX),
            ExitWatchError::Failed(ReadFailure::Identity),
            3000,
        )
    });
    assert_eq!(failed, []);
    assert_eq!(sim.tracker.generation(sid(1)), Some(next));
}

#[test]
fn a_gone_process_at_registration_is_a_verified_exit() {
    let mut sim = Sim::new(starts("codex", CODEX, 0));
    sim.attach(local(1), true);
    sim.run(3000);
    let generation = sim.tracker.generation(sid(1)).unwrap();
    let tracker = &mut sim.tracker;
    let actions = sim.hub.batch(|b| {
        tracker.watch_failed(
            b,
            sid(1),
            generation,
            identity(CODEX),
            ExitWatchError::Gone,
            3000,
        )
    });
    assert_eq!(actions, [Action::DropWatch { session: sid(1) }]);
    assert_eq!(sim.hub.snapshot().rows, []);
}

#[test]
fn a_managed_takeover_stops_all_work_for_the_pane() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.attach(local(1), true);
    sim.run(3000);
    sim.hub.batch(|b| b.mark_managed(sid(1)));
    let actions = sim.tracker.forget(sid(1));
    assert_eq!(actions, [Action::DropWatch { session: sid(1) }]);
    sim.act(actions);
    let reads = sim.reads.len();
    sim.tracker.evidence(sid(1), Evidence::Submit, 3001);
    sim.run(9000);
    assert_eq!((sim.reads.len(), sim.hub.snapshot().rows.len()), (reads, 0));
}

#[test]
fn switching_off_drops_every_wait_and_leaves_no_work() {
    let mut sim = Sim::new(starts("codex", CODEX, 0));
    sim.attach(local(1), true);
    sim.attach(local(2), true);
    sim.run(3000);
    let mut dropped = sim.tracker.shutdown();
    dropped.sort_by_key(|a| match a {
        Action::DropWatch { session } | Action::WatchExit { session, .. } => session.get(),
    });
    assert_eq!(
        dropped,
        [
            Action::DropWatch { session: sid(1) },
            Action::DropWatch { session: sid(2) }
        ]
    );
    assert_eq!(sim.tracker.next_due(), None);
}

#[test]
fn a_failed_exit_registration_is_asked_again_when_a_read_verifies_the_run() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.failing_watches = 1;
    sim.attach(local(1), true);
    sim.run(3000);
    // The first wait failed; the retry read verified the run and asked again.
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));
    assert_eq!(sim.watches[&sid(1)].1, identity(CLAUDE));
    sim.exit(1, CLAUDE);
    assert_eq!(sim.hub.snapshot().rows, []);
}

#[test]
fn exit_registration_that_keeps_failing_stops_reading_and_leaves_the_run_stale() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.failing_watches = usize::MAX;
    sim.attach(local(1), true);
    sim.run(10_000);
    let reads = sim.reads.len();
    sim.run(40_000);
    assert_eq!(sim.reads.len(), reads);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
    assert_eq!(sim.tracker.next_due(), None);
    // The next submit makes one more attempt, and only one.
    sim.evidence(1, Evidence::Submit);
    sim.run(60_000);
    assert_eq!(sim.reads.len(), reads + 1);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
}

#[test]
fn interactive_evidence_ends_with_its_window() {
    // `vim` first, read as another process; a CLI that changes no mode later.
    let mut sim = Sim::new(Box::new(|_, at| {
        if at < 10_000 {
            ForegroundRead::OtherProcess
        } else {
            agent("codex", CODEX)
        }
    }));
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(60_000);
    assert!(!sim.tracker.reading(sid(1)));
    sim.evidence(1, Evidence::Submit);
    sim.run(65_000);
    assert_eq!(sim.agent(1), None);
    // Only a new fresh edge is evidence for this run.
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(66_000);
    assert_eq!(sim.agent(1).as_deref(), Some("codex"));
}

#[test]
fn a_slow_second_read_is_not_300_ms_after_the_first() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.delay = Box::new(|at| if at == 250 { 220 } else { 10 });
    sim.attach(local(1), true);
    sim.run(200);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    // Read 1 issued at 150 and applied at 160; read 2 issued at 250 and
    // applied at 470, 310 ms after read 1 but sampled 90 ms after it.
    sim.run(480);
    assert_eq!(sim.agent(1), None);
    sim.run(530);
    let reads: Vec<u64> = sim.reads.iter().map(|(_, at)| *at).collect();
    assert_eq!(reads, [150, 250, 510]);
    assert_eq!(sim.agent(1).as_deref(), Some("claude-code"));
}

#[test]
fn a_read_in_flight_when_the_run_exits_changes_nothing() {
    let mut sim = Sim::new(Box::new(|_, at| match at {
        3100..3200 => ForegroundRead::Failed(ReadFailure::Snapshot),
        ..3500 => agent("claude-code", CLAUDE),
        _ => ForegroundRead::NoForeground,
    }));
    sim.delay = Box::new(|at| if at == 3150 { 1000 } else { 10 });
    sim.attach(local(1), true);
    sim.run(3000);
    let before = sim.tracker.generation(sid(1)).unwrap();
    // A submit's check read leaves at 3150 and fails at 4150.
    sim.evidence(1, Evidence::Submit);
    sim.run(3500);
    assert_eq!(sim.in_flight.len(), 1);
    sim.exit(1, CLAUDE);
    assert!(sim.tracker.generation(sid(1)).unwrap() > before);
    let reads = sim.reads.len();
    sim.run(9000);
    // The late failure neither retries on an idle shell nor shows anything.
    assert_eq!(sim.reads.len(), reads);
    assert_eq!(sim.hub.snapshot().rows, []);
    assert!(!sim.tracker.reading(sid(1)));
}

#[test]
fn a_mode_edge_is_read_within_50_ms_when_a_probe_is_due_later() {
    let mut sim = Sim::new(Box::new(|_, _| ForegroundRead::NoForeground));
    sim.attach(local(1), false);
    sim.run(60);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(5000);
    assert_eq!(sim.reads[0].1, 110);
}

#[test]
fn a_reset_moves_the_hub_and_the_tracker_together() {
    let mut sim = Sim::new(starts("codex", CODEX, 0));
    sim.attach(local(1), true);
    sim.run(3000);
    let before = sim.tracker.generation(sid(1)).unwrap();
    let tracker = &mut sim.tracker;
    let actions = sim.hub.batch(|b| tracker.reset(b, sid(1)));
    assert_eq!(actions, [Action::DropWatch { session: sid(1) }]);
    sim.act(actions);
    assert_eq!(sim.hub.snapshot().rows, []);
    assert!(sim.tracker.generation(sid(1)).unwrap() > before);
    // New evidence binds again under the generation both sides share.
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(6000);
    assert_eq!(sim.agent(1).as_deref(), Some("codex"));
}

/// The reads of session 1 at or after `from` and before `to`.
fn reads_between(sim: &Sim, from: u64, to: u64) -> Vec<u64> {
    sim.reads
        .iter()
        .filter(|(s, at)| *s == sid(1) && (from..to).contains(at))
        .map(|(_, at)| *at)
        .collect()
}

/// `vim` until 300, an idle prompt until 700, then a CLI that changes no
/// mode.
fn vim_then_codex() -> World {
    Box::new(|_, at| match at {
        ..300 => ForegroundRead::OtherProcess,
        300..700 => ForegroundRead::NoForeground,
        _ => agent("codex", CODEX),
    })
}

#[test]
fn one_commands_interactive_evidence_never_binds_the_next() {
    // With marks: `vim`'s prompt return ends its evidence.
    let mut sim = Sim::new(vim_then_codex());
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(300);
    sim.evidence(1, Evidence::PromptReturn);
    sim.run(700);
    sim.evidence(1, Evidence::Submit);
    sim.run(10_000);
    assert_eq!(sim.agent(1), None);

    // Without marks: the idle read after `vim` was read ends it.
    let mut sim = Sim::new(vim_then_codex());
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(700);
    sim.evidence(1, Evidence::Submit);
    sim.run(10_000);
    assert_eq!(sim.agent(1), None);

    // Trusted attach evidence ends the same way.
    let mut sim = Sim::new(vim_then_codex());
    sim.attach(local(1), true);
    sim.run(700);
    sim.evidence(1, Evidence::Submit);
    sim.run(10_000);
    assert_eq!(sim.agent(1), None);

    // Without marks, an edge `vim` makes after it was last read (at 150)
    // goes at the idle read that follows it (at 330).
    let mut sim = Sim::new(vim_then_codex());
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(280);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(700);
    sim.evidence(1, Evidence::Submit);
    sim.run(10_000);
    assert_eq!(sim.agent(1), None);

    // Without marks, `vim` read once and then a CLI with no idle read
    // between them: the CLI keeps only evidence from after `vim`'s read.
    let mut sim = Sim::new(Box::new(|_, at| match at {
        ..300 => ForegroundRead::OtherProcess,
        300..400 => ForegroundRead::NoForeground,
        _ => agent("codex", CODEX),
    }));
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(400);
    sim.evidence(1, Evidence::Submit);
    sim.run(10_000);
    assert_eq!(sim.agent(1), None);

    // A command that quits before any read sees it: only its prompt
    // return ends its evidence, since a first idle read is inconclusive.
    let mut sim = Sim::new(starts("codex", CODEX, 700));
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(130);
    sim.evidence(1, Evidence::PromptReturn);
    sim.run(700);
    sim.evidence(1, Evidence::Submit);
    sim.run(10_000);
    assert_eq!(sim.agent(1), None);
}

#[test]
fn a_slow_idle_read_keeps_the_edge_of_the_next_command() {
    let mut sim = Sim::new(vim_then_codex());
    sim.delay = Box::new(|at| if at == 550 { 400 } else { 10 });
    sim.attach(local(1), false);
    sim.run(100);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    // The idle read leaves at 550 and lands at 950, after the next
    // command's submit and edge: it clears only what came before 550.
    sim.run(700);
    sim.evidence(1, Evidence::Submit);
    sim.run(720);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(5000);
    assert_eq!(sim.agent(1).as_deref(), Some("codex"));
}

#[test]
fn a_submit_during_a_window_gets_its_own_probes_after_it() {
    // A submit once the last probe has left opens its own window.
    let mut sim = Sim::new(Box::new(|_, _| ForegroundRead::NoForeground));
    sim.attach(local(1), false);
    sim.run(2005);
    assert_eq!(sim.in_flight.len(), 1);
    sim.evidence(1, Evidence::Submit);
    sim.run(10_000);
    assert_eq!(reads_between(&sim, 2001, 10_000), [2155, 2555, 3305, 4005]);

    // One before it waits for the last probe, then starts from its time.
    let mut sim = Sim::new(Box::new(|_, _| ForegroundRead::NoForeground));
    sim.attach(local(1), false);
    sim.run(1900);
    sim.evidence(1, Evidence::Submit);
    sim.run(10_000);
    assert_eq!(
        reads_between(&sim, 1900, 10_000),
        [2000, 2050, 2450, 3200, 3900]
    );
}

#[test]
fn enter_to_a_run_without_an_exit_wait_opens_one_window_per_spacing() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.failing_watches = usize::MAX;
    sim.attach(local(1), true);
    sim.run(10_000);
    assert_eq!(sim.tracker.next_due(), None);
    for at in [10_000, 10_200, 10_400] {
        sim.run(at);
        sim.evidence(1, Evidence::Submit);
    }
    sim.run(12_000);
    // One read within 2 s, and one held read after it.
    assert_eq!(reads_between(&sim, 10_000, 12_000), [10_150]);
    sim.run(20_000);
    assert_eq!(reads_between(&sim, 12_000, 20_000), [12_000]);
    // Enter every 200 ms for 10 s: one read per spacing.
    while sim.now < 30_000 {
        sim.evidence(1, Evidence::Submit);
        let next = sim.now + 200;
        sim.run(next);
    }
    assert!(reads_between(&sim, 20_000, 30_000).len() <= 6);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
}

#[test]
fn any_evidence_for_a_run_without_an_exit_wait_opens_one_window_per_spacing() {
    // A mode edge every 10 ms; boundaries every 10 ms; Enter with an edge
    // every 500 ms, as a TUI does. Each read would ask for the wait again.
    let streams: [(u64, &[Evidence]); 3] = [
        (10, &[Evidence::ModeEdge { fresh: true }]),
        (10, &[Evidence::CommandStart, Evidence::PromptReturn]),
        (500, &[Evidence::Submit, Evidence::ModeEdge { fresh: true }]),
    ];
    for (every, evidence) in streams {
        let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
        sim.failing_watches = usize::MAX;
        sim.attach(local(1), true);
        sim.run(10_000);
        assert_eq!(sim.tracker.next_due(), None);
        let mut i = 0;
        while sim.now < 20_000 {
            sim.evidence(1, evidence[i % evidence.len()]);
            if every == 500 {
                // Enter and its edge arrive together.
                sim.evidence(1, evidence[1]);
            }
            i += 1;
            let next = sim.now + every;
            sim.run(next);
        }
        let reads = reads_between(&sim, 10_000, 20_000).len();
        assert!(reads <= 6, "{reads} reads for {evidence:?}");
        assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
    }
}

#[test]
fn boundaries_on_a_fresh_run_open_one_window_per_spacing() {
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.attach(local(1), true);
    sim.run(3000);
    let mut command = true;
    while sim.now < 13_000 {
        let evidence = if command {
            Evidence::CommandStart
        } else {
            Evidence::PromptReturn
        };
        command = !command;
        sim.evidence(1, evidence);
        let next = sim.now + 10;
        sim.run(next);
    }
    // About one read per 2 s, against six a second before.
    assert!(reads_between(&sim, 3000, 13_000).len() <= 6);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));
}

#[test]
fn mode_edges_with_no_fresh_run_read_within_a_budget() {
    let mut sim = Sim::new(Box::new(|_, at| {
        if (at / 100) % 2 == 0 {
            ForegroundRead::OtherProcess
        } else {
            ForegroundRead::NoForeground
        }
    }));
    sim.attach(local(1), false);
    sim.run(100);
    while sim.now < 10_100 {
        sim.evidence(1, Evidence::ModeEdge { fresh: true });
        let next = sim.now + 10;
        sim.run(next);
    }
    sim.run(20_000);
    // Six budget periods at most: per period a window's four probes, the
    // edge reads and one shared read. Before, a read every 60 ms.
    let budget = 6 * (PROBES_MS.len() + EDGE_READS + 1);
    let reads = reads_between(&sim, 0, 20_000);
    assert!(reads.len() <= budget, "{} reads", reads.len());
    // The first edge is still read within 50 ms, and reading stops.
    assert_eq!(reads[0], 150);
    assert!(!sim.tracker.reading(sid(1)));
}

#[test]
fn an_identity_that_changes_on_every_read_stops_after_the_window() {
    // Every read finds a new process.
    let mut sim = Sim::new(Box::new(|_, at| agent("codex", u32::try_from(at).unwrap())));
    sim.attach(local(1), true);
    sim.run(10_000);
    let reads = reads_between(&sim, 0, 10_000);
    // The second identity, read after the first, keeps no evidence from
    // before that read, so nothing asks for a confirmation after it: only
    // the window's planned probes read. Were that evidence kept, the one
    // confirmation allowed after the last probe would still end it.
    assert_eq!(reads, [150, 510, 1300, 2000]);
    assert_eq!(sim.agent(1), None);
    assert_eq!(sim.tracker.next_due(), None);
}

#[test]
fn another_process_in_front_of_a_stale_run_keeps_its_retries() {
    // The exit wait fails once; the retry at 770 finds the agent's tool.
    let mut sim = Sim::new(Box::new(|_, at| match at {
        700..800 => ForegroundRead::OtherProcess,
        _ => agent("claude-code", CLAUDE),
    }));
    sim.failing_watches = 1;
    sim.attach(local(1), true);
    sim.run(5000);
    assert_eq!(reads_between(&sim, 520, 5000), [770, 1780]);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));
    assert_eq!(sim.watches[&sid(1)].1, identity(CLAUDE));
    sim.exit(1, CLAUDE);
    assert_eq!(sim.hub.snapshot().rows, []);

    // With another process on every read, the retries still end.
    let mut sim = Sim::new(Box::new(|_, at| match at {
        ..600 => agent("claude-code", CLAUDE),
        _ => ForegroundRead::OtherProcess,
    }));
    sim.failing_watches = usize::MAX;
    sim.attach(local(1), true);
    sim.run(40_000);
    assert_eq!(reads_between(&sim, 520, 40_000), [770, 1780, 4790]);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
    assert_eq!(sim.tracker.next_due(), None);

    // Read failures keep their retries the same way.
    let mut sim = Sim::new(Box::new(|_, at| match at {
        3100..3200 => ForegroundRead::Failed(ReadFailure::Snapshot),
        3300..3500 => ForegroundRead::OtherProcess,
        _ => agent("claude-code", CLAUDE),
    }));
    sim.attach(local(1), true);
    sim.run(3000);
    sim.evidence(1, Evidence::Submit);
    sim.run(4000);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
    sim.run(6000);
    assert_eq!(reads_between(&sim, 3000, 6000), [3150, 3410, 4420]);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), false)));
}

#[test]
fn a_dropped_link_with_a_read_in_flight_shows_nothing_until_rebind() {
    // The confirming read leaves at 510 and lands at 610.
    let mut sim = Sim::new(starts("claude-code", CLAUDE, 0));
    sim.delay = Box::new(|at| if at == 510 { 100 } else { 10 });
    sim.attach(in_pane(1, 7), true);
    sim.run(550);
    assert_eq!(sim.in_flight.len(), 1);
    let tracker = &mut sim.tracker;
    let actions = sim.hub.batch(|b| tracker.disconnected(b, sid(1)));
    sim.act(actions);
    let reads = sim.reads.len();
    sim.run(4000);
    assert_eq!(sim.hub.snapshot().rows, []);
    assert_eq!(sim.reads.len(), reads);
    // Evidence for the dropped session reads nothing either.
    sim.evidence(1, Evidence::Submit);
    sim.run(6000);
    assert_eq!(sim.reads.len(), reads);
    assert_eq!(sim.tracker.next_due(), None);
}

#[test]
fn a_retry_in_flight_for_a_stale_run_stays_stale_after_a_drop() {
    let mut sim = Sim::new(Box::new(|session, at| match at {
        3100..3200 if session == sid(1) => ForegroundRead::Failed(ReadFailure::Snapshot),
        _ => agent("claude-code", CLAUDE),
    }));
    // The retry at 3410 is slow, and lands after the drop.
    sim.delay = Box::new(|at| if at == 3410 { 500 } else { 10 });
    sim.attach(in_pane(1, 7), true);
    sim.run(3000);
    sim.evidence(1, Evidence::Submit);
    sim.run(3500);
    assert_eq!(sim.in_flight.len(), 1);
    let tracker = &mut sim.tracker;
    let actions = sim.hub.batch(|b| tracker.disconnected(b, sid(1)));
    sim.act(actions);
    sim.run(6000);
    assert_eq!(sim.shown(1), Some(("claude-code".into(), true)));
    // The rebind still verifies the kept run.
    let rebound = sim.hub.batch(|b| b.rebind(sid(1), in_pane(2, 7))).unwrap();
    let now = sim.now;
    let actions = sim
        .tracker
        .rebind(sid(1), sid(2), ProbeRoot::new(2), rebound, now);
    sim.act(actions);
    assert!(rebound.kept);
    sim.run(9000);
    assert_eq!(sim.shown(2), Some(("claude-code".into(), false)));
    assert_eq!(sim.watches[&sid(2)], (rebound.generation, identity(CLAUDE)));
}

#[test]
fn a_replacement_keeps_the_windows_remaining_probes() {
    let mut sim = Sim::new(Box::new(|_, at| {
        if at < 3000 {
            agent("claude-code", CLAUDE)
        } else {
            agent("codex", CODEX)
        }
    }));
    sim.attach(local(1), true);
    sim.run(2500);
    sim.watches.clear();
    sim.run(3100);
    // No mode edge: Codex has no interactive evidence yet.
    sim.evidence(1, Evidence::CommandStart);
    sim.run(6000);
    assert_eq!(reads_between(&sim, 3100, 6000), [3250, 3650, 4400, 5100]);
    assert_eq!(sim.agent(1), None);
}

#[test]
fn a_command_started_while_a_prompt_return_read_is_in_flight_is_looked_for() {
    let mut sim = Sim::new(Box::new(|_, at| match at {
        ..3000 => agent("codex", CODEX),
        3000..3300 => ForegroundRead::NoForeground,
        _ => agent("claude-code", CLAUDE),
    }));
    sim.delay = Box::new(|at| if at == 3250 { 300 } else { 10 });
    sim.attach(local(1), true);
    sim.run(3100);
    assert_eq!(sim.agent(1).as_deref(), Some("codex"));
    sim.evidence(1, Evidence::PromptReturn);
    // The read that will find the prompt leaves at 3250 and lands at 3550;
    // Claude starts at 3300 with its own submit and edge.
    sim.run(3300);
    sim.evidence(1, Evidence::Submit);
    sim.evidence(1, Evidence::ModeEdge { fresh: true });
    sim.run(6000);
    assert_eq!(sim.agent(1).as_deref(), Some("claude-code"));
}

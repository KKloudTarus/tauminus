// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The task, driven through the feed as the session path drives it, on a
//! paused clock, against the fake probe.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tauminus_domain::{HostRef, SessionId, SessionKind, SessionMeta, TerminalSize};
use tokio::sync::mpsc;

use tauminus_domain::agent_gate::Refusal;
use tauminus_domain::agent_status::{
    Activity, Evidence, HostTime, ScreenReport, Source, Stamp, TurnResult,
};

use super::Driver;
use crate::observer::fake::{FakeProbe, identity};
use crate::observer::feed::{Feed, PaneFeed};
use crate::observer::{ObservationHub, Observations, ObserverMode};
use crate::ports::{
    Candidate, CliId, ForegroundProbe, ForegroundRead, ObserverCapability, OutputTap, PaneSignal,
    ProbeRoot, ReadFailure, Repaint, RuleRef, ScreenCheckpoint, ScreenModel, Unavailable,
};

const CLAUDE: u32 = 10;
const CODEX: u32 = 20;

fn root(session: u64) -> ProbeRoot {
    ProbeRoot::new(100 + session)
}

fn agent(cli: &str, pid: u32) -> ForegroundRead {
    ForegroundRead::Candidate(Candidate {
        cli: CliId::new(cli).unwrap(),
        process: identity(pid),
    })
}

struct World {
    hub: Arc<ObservationHub>,
    probe: Arc<FakeProbe>,
    feed: Option<Feed>,
    task: tokio::task::JoinHandle<()>,
}

impl World {
    fn new() -> Self {
        Self::with_capacity(crate::observer::feed::EVIDENCE_QUEUE)
    }

    fn with_capacity(capacity: usize) -> Self {
        Self::build(capacity, None)
    }

    /// A world whose task reads screens with `model`.
    fn reading(model: Arc<dyn ScreenModel>) -> Self {
        Self::build(crate::observer::feed::EVIDENCE_QUEUE, Some(model))
    }

    fn build(capacity: usize, model: Option<Arc<dyn ScreenModel>>) -> Self {
        let hub = Arc::new(ObservationHub::new(ObserverMode::Passive));
        let probe = Arc::new(FakeProbe::new(ObserverCapability::Supported));
        hub.register_backend(HostRef::Local, probe.capability());
        let (feed, queues) = Feed::with_capacity(Arc::clone(&hub), capacity);
        let driver = Driver::new(
            Arc::clone(&hub),
            Arc::clone(&probe) as Arc<dyn ForegroundProbe>,
            queues,
        );
        let driver = match model {
            Some(model) => driver.with_screens(model),
            None => driver,
        };
        Self {
            hub,
            probe,
            feed: Some(feed),
            task: tokio::spawn(driver.run()),
        }
    }

    fn feed(&self) -> &Feed {
        self.feed.as_ref().unwrap()
    }

    /// A local shell attaches, idle at its prompt.
    fn attach(&self, session: u64) -> Arc<PaneFeed> {
        self.probe.set(root(session), ForegroundRead::NoForeground);
        self.feed()
            .attach(
                SessionId::new(session.into()),
                &SessionMeta::local(),
                Some(root(session)),
            )
            .unwrap()
    }

    fn end(&self, session: u64) {
        self.feed()
            .ended(SessionId::new(session.into()), SessionKind::Local);
    }

    /// The activity the pane's run shows.
    fn activity(&self, session: u64) -> Option<Activity> {
        self.hub
            .snapshot()
            .rows
            .into_iter()
            .find(|row| row.session == SessionId::new(session.into()))
            .map(|row| row.status.activity)
    }

    /// The CLI the pane has a badge of.
    fn badge(&self, session: u64) -> Option<String> {
        self.hub
            .snapshot()
            .badges
            .into_iter()
            .find(|badge| badge.session == SessionId::new(session.into()))
            .map(|badge| badge.cli.as_str().to_owned())
    }

    /// Whether the pane's run is stale.
    fn stale(&self, session: u64) -> Option<bool> {
        self.hub
            .snapshot()
            .rows
            .into_iter()
            .find(|row| row.session == SessionId::new(session.into()))
            .map(|row| row.status.stale)
    }

    /// The CLI the pane shows.
    fn shown(&self, session: u64) -> Option<String> {
        self.hub
            .snapshot()
            .rows
            .into_iter()
            .find(|row| row.session == SessionId::new(session.into()))
            .map(|row| row.status.cli.as_str().to_owned())
    }
}

async fn wait(ms: u64) {
    tokio::time::sleep(Duration::from_millis(ms)).await;
}

/// The user types a CLI's name at the shell, and the CLI turns its modes
/// on.
fn starts(world: &World, pane: &PaneFeed, session: u64, cli: &str, pid: u32) {
    pane.submitted_lines(1);
    world.probe.set(root(session), agent(cli, pid));
    pane.output(b"\x1b[?2004h\x1b[?1049h");
}

#[tokio::test(start_paused = true)]
async fn a_cli_started_by_hand_shows_and_goes_with_its_exit() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    let attach_reads = world.probe.batches();
    assert_eq!(world.shown(1), None);

    starts(&world, &pane, 1, "claude-code", CLAUDE);
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
    assert_eq!(world.probe.waits(), 1, "its exit is waited for");
    // Bound: nothing more is read.
    let bound_reads = world.probe.batches();
    assert!(bound_reads > attach_reads);
    wait(20_000).await;
    assert_eq!(world.probe.batches(), bound_reads);

    // It exits: the wait fires and the row goes.
    world.probe.set(root(1), ForegroundRead::NoForeground);
    world.probe.exit(identity(CLAUDE));
    wait(10).await;
    assert_eq!(world.shown(1), None);
    assert_eq!(world.probe.waits(), 0);
}

/// The system stops telling of the exit: the row turns stale, the process is
/// read and waited for again, and its exit is seen without any input.
#[tokio::test(start_paused = true)]
async fn a_lost_wait_is_asked_for_again_and_sees_the_exit() {
    let world = World::new();
    let pane = world.attach(1);
    starts(&world, &pane, 1, "claude-code", CLAUDE);
    wait(3000).await;
    assert_eq!((world.stale(1), world.probe.waits()), (Some(false), 1));
    let reads = world.probe.batches();

    world.probe.lose_waits(identity(CLAUDE));
    wait(1).await;
    assert_eq!((world.stale(1), world.probe.waits()), (Some(true), 0));
    wait(30_000).await;
    assert_eq!((world.stale(1), world.probe.waits()), (Some(false), 1));
    let again = world.probe.batches();
    assert!(again > reads);
    // Then nothing more is read.
    wait(60_000).await;
    assert_eq!(world.probe.batches(), again);

    world.probe.set(root(1), ForegroundRead::NoForeground);
    world.probe.exit(identity(CLAUDE));
    wait(10).await;
    assert_eq!(world.shown(1), None);
}

/// The same while no read finds it in front: in the background, behind another
/// program, or where the reads fail.
#[tokio::test(start_paused = true)]
async fn a_wait_lost_behind_something_else_is_asked_for_again() {
    for read in [
        ForegroundRead::Unavailable(Unavailable::Suspended),
        ForegroundRead::OtherProcess,
        ForegroundRead::Failed(ReadFailure::Identity),
    ] {
        let world = World::new();
        let pane = world.attach(1);
        starts(&world, &pane, 1, "claude-code", CLAUDE);
        wait(3000).await;
        world.probe.set(root(1), read.clone());
        world.probe.lose_waits(identity(CLAUDE));
        wait(30_000).await;
        assert_eq!(
            (world.stale(1), world.probe.waits()),
            (Some(true), 1),
            "{read:?}"
        );
        let reads = world.probe.batches();
        wait(60_000).await;
        assert_eq!(world.probe.batches(), reads, "nothing is polled");
        world.probe.exit(identity(CLAUDE));
        wait(10).await;
        assert_eq!(world.shown(1), None, "{read:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_idle_shell_is_never_polled() {
    let world = World::new();
    let _pane = world.attach(1);
    wait(5000).await;
    // The attach window's probes, then nothing.
    assert_eq!(world.probe.batches(), 4);
    wait(60_000).await;
    assert_eq!(world.probe.batches(), 4);
}

#[tokio::test(start_paused = true)]
async fn the_end_drops_the_wait_and_releases_the_claim() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
    world.end(1);
    wait(10).await;
    assert_eq!(world.shown(1), None);
    assert_eq!(world.probe.waits(), 0);
    assert_eq!(world.hub.detector(SessionId::new(1)), None);
}

#[tokio::test(start_paused = true)]
async fn two_panes_read_together_in_one_batch() {
    let world = World::new();
    let first = world.attach(1);
    let second = world.attach(2);
    wait(3000).await;
    let before = world.probe.batches();
    starts(&world, &first, 1, "claude-code", CLAUDE);
    starts(&world, &second, 2, "claude-code", CLAUDE + 1);
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
    assert_eq!(world.shown(2).as_deref(), Some("claude-code"));
    // Each probe served both panes: no more batches than one pane needs.
    let both = world.probe.batches() - before;

    let world = World::new();
    let only = world.attach(1);
    wait(3000).await;
    let before = world.probe.batches();
    starts(&world, &only, 1, "claude-code", CLAUDE);
    wait(3000).await;
    assert_eq!(both, world.probe.batches() - before);
}

#[tokio::test(start_paused = true)]
async fn a_lost_item_resyncs_the_pane_from_its_modes() {
    /// The CLI starts with room for `capacity` queued items.
    async fn run(capacity: usize) -> Option<String> {
        let world = World::with_capacity(capacity);
        let pane = world.attach(1);
        // Before the task reads the queue: with room for two, the edge is
        // lost.
        pane.submitted_lines(1);
        world.probe.set(root(1), agent("claude-code", CLAUDE));
        pane.output(b"\x1b]133;C\x07\x1b[?1049h");
        wait(3000).await;
        world.shown(1)
    }
    // Nothing lost: the fresh edge binds.
    assert_eq!(run(64).await.as_deref(), Some("claude-code"));
    // Lost: the resync carries the modes on now, a trusted interactive state,
    // and with the verified identity it binds. The pane says nothing more.
    assert_eq!(run(2).await.as_deref(), Some("claude-code"));
}

/// The app starts again while a program runs in a shell its holder kept.
#[tokio::test(start_paused = true)]
async fn a_cli_that_ran_on_without_the_app_shows_again() {
    let world = World::new();
    let restored = |session: u64, picture: &[u8]| {
        let pane = world.attach(session);
        for paint in [
            Repaint::Start { fresh: true },
            Repaint::Bytes(picture.to_vec()),
            Repaint::End { same: false },
        ] {
            pane.repaint(&paint);
        }
        pane
    };
    let _cli = restored(1, b"\x1b[?1049h\x1b[?2004h");
    world.probe.set(root(1), agent("claude-code", CLAUDE));
    // One that turned no mode on, as `codex exec`: a mark and no row.
    let _quiet = restored(2, b"working");
    world.probe.set(root(2), agent("codex", CODEX));
    // The shell at its prompt, with its line editor's bracketed paste. That
    // is not the evidence of what is typed there at once, and Enter while the
    // picture is painted leaves none either.
    let prompt = restored(3, b"$ \x1b[?2004h");
    let typed = world.attach(4);
    typed.repaint(&Repaint::Start { fresh: true });
    typed.repaint(&Repaint::Bytes(b"$ \x1b[?2004h".to_vec()));
    typed.submitted_lines(1);
    typed.repaint(&Repaint::End { same: false });
    // Nor does Enter before it, which reached the shell after the picture.
    let early = world.attach(5);
    early.submitted_lines(1);
    for paint in [
        Repaint::Start { fresh: true },
        Repaint::Bytes(b"$ \x1b[?2004h".to_vec()),
        Repaint::End { same: false },
    ] {
        early.repaint(&paint);
    }
    wait(100).await;
    prompt.submitted_lines(1);
    for pane in [3, 4, 5] {
        world.probe.set(root(pane), agent("codex", CODEX));
    }
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
    assert_eq!(
        [2, 3, 4, 5].map(|pane| world.shown(pane)),
        [const { None }; 4]
    );
    let badges = [2, 3, 4, 5].map(|pane| world.badge(pane));
    assert_eq!(badges, [(); 4].map(|()| Some("codex".to_owned())));
}

/// The holder's records in the picture name the agent, so its row comes back
/// with what it said, though the picture has no mode and a line follows it.
#[tokio::test(start_paused = true)]
async fn a_record_in_the_picture_brings_the_row_back() {
    let world = World::new();
    let pane = world.attach(1);
    let records = b"\x1b]7501;state=clear\x07\x1b]7501;state=blocked:app=codex\x07";
    world.probe.set(root(1), agent("codex", CODEX));
    // The order the session paints in.
    pane.repaint(&Repaint::Start { fresh: true });
    pane.status().repaint_start();
    pane.repaint(&Repaint::Bytes(records.to_vec()));
    pane.status().repaint(records, false);
    pane.repaint(&Repaint::End { same: false });
    assert!(pane.status().repaint_end());
    pane.reported();
    pane.submitted_lines(1);
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
    assert_eq!(world.activity(1), Some(Activity::NeedsInput));
}

/// Enter outdates the modes of a picture however soon it follows, also within
/// the same millisecond. What the program turns on after it is its own.
#[tokio::test(start_paused = true)]
async fn a_line_typed_right_after_the_picture_outdates_its_modes() {
    for micros in [0, 500, 1000] {
        for own in [false, true] {
            let world = World::new();
            let pane = world.attach(1);
            pane.repaint(&Repaint::Start { fresh: true });
            pane.repaint(&Repaint::Bytes(b"$ \x1b[?2004h".to_vec()));
            pane.repaint(&Repaint::End { same: false });
            tokio::time::advance(Duration::from_micros(micros)).await;
            pane.submitted_lines(1);
            pane.output(b"\x1b[?2004l");
            world.probe.set(root(1), agent("codex", CODEX));
            if own {
                pane.output(b"\x1b[?2004h");
            }
            wait(3000).await;
            let row = own.then(|| "codex".to_owned());
            let mark = (!own).then(|| "codex".to_owned());
            assert_eq!(
                (world.shown(1), world.badge(1), world.probe.waits()),
                (row, mark, usize::from(own)),
                "{micros} us, modes of its own: {own}"
            );
        }
    }
}

/// Another pane fills the shared queue before the observer reads it. Whatever
/// finds no room there reaches it all the same, also when the pane says nothing
/// more: the picture of an agent, and Enter at a prompt after the picture.
#[tokio::test(start_paused = true)]
async fn a_full_queue_loses_neither_the_picture_nor_the_line_after_it() {
    let queue = crate::observer::feed::EVIDENCE_QUEUE;
    for queued in queue - 3..=queue {
        let world = World::new();
        let noisy = world.attach(9);
        for _ in 0..queued {
            noisy.submitted_lines(1);
        }
        let paint = |session, picture: &[u8]| {
            let pane = world.attach(session);
            pane.repaint(&Repaint::Start { fresh: true });
            pane.repaint(&Repaint::Bytes(picture.to_vec()));
            pane.repaint(&Repaint::End { same: false });
            pane
        };
        let _agent = paint(1, b"\x1b[?2004h");
        world.probe.set(root(1), agent("claude-code", CLAUDE));
        // One-shot, behind the line editor's bracketed paste.
        let prompt = paint(2, b"$ \x1b[?2004h");
        prompt.submitted_lines(1);
        prompt.output(b"\x1b[?2004l");
        world.probe.set(root(2), agent("codex", CODEX));
        // The same, and its editor's mode stays on.
        let still = paint(3, b"$ \x1b[?2004h");
        still.submitted_lines(1);
        world.probe.set(root(3), agent("codex", CODEX + 1));
        wait(3000).await;
        assert_eq!(
            [1, 2, 3].map(|pane| (world.shown(pane), world.badge(pane))),
            [
                (Some("claude-code".to_owned()), None),
                (None, Some("codex".to_owned())),
                (None, Some("codex".to_owned())),
            ],
            "{queued} queued before"
        );
        assert_eq!(world.probe.waits(), 1, "{queued} queued before");
    }
}

/// Nothing is read of an idle pane and nothing is queued: the picture alone
/// wakes the observer.
#[tokio::test(start_paused = true)]
async fn a_picture_is_enough_to_look_again() {
    let world = World::new();
    let pane = world.attach(1);
    wait(60_000).await;
    world.probe.set(root(1), agent("claude-code", CLAUDE));
    pane.repaint(&Repaint::Start { fresh: false });
    pane.repaint(&Repaint::Bytes(b"\x1b[?1049h".to_vec()));
    pane.repaint(&Repaint::End { same: false });
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
}

/// What is still queued when a line finds no room came before that line: a mode
/// an earlier program turned on is not the evidence of the one it starts.
#[tokio::test(start_paused = true)]
async fn a_lost_line_outdates_what_is_still_queued() {
    let world = World::with_capacity(2);
    let pane = world.attach(1);
    pane.submitted_lines(1);
    pane.output(b"\x1b[?2004h");
    pane.submitted_lines(1);
    world.probe.set(root(1), agent("codex", CODEX));
    wait(3000).await;
    assert_eq!(world.shown(1), None);
    assert_eq!(world.badge(1).as_deref(), Some("codex"));
    // What it turns on itself is.
    pane.output(b"\x1b[?1049h");
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
}

/// The observer's task taken step by step, with a pane that has codex in front.
struct Steps {
    hub: Arc<ObservationHub>,
    probe: Arc<FakeProbe>,
    driver: Driver,
    pane: Arc<PaneFeed>,
    feed: Feed,
}

impl Steps {
    fn new(capacity: usize) -> Self {
        let hub = Arc::new(ObservationHub::new(ObserverMode::Passive));
        let probe = Arc::new(FakeProbe::new(ObserverCapability::Supported));
        hub.register_backend(HostRef::Local, probe.capability());
        let (feed, queues) = Feed::with_capacity(Arc::clone(&hub), capacity);
        let driver = Driver::new(
            Arc::clone(&hub),
            Arc::clone(&probe) as Arc<dyn ForegroundProbe>,
            queues,
        );
        probe.set(root(1), agent("codex", CODEX));
        let pane = feed
            .attach(SessionId::new(1), &SessionMeta::local(), Some(root(1)))
            .unwrap();
        Self {
            hub,
            probe,
            driver,
            pane,
            feed,
        }
    }

    /// The picture of the restored terminal: a mode that programs turn on is on.
    fn picture(&self) {
        self.pane.repaint(&Repaint::Start { fresh: true });
        self.pane
            .repaint(&Repaint::Bytes(b"$ \x1b[?2004h".to_vec()));
        self.pane.repaint(&Repaint::End { same: false });
    }

    /// The reads of the next seconds, and how many those were. `meanwhile` gets
    /// the number of the one that is under way.
    async fn read(&mut self, meanwhile: impl Fn(&PaneFeed, usize)) -> usize {
        let mut reads = 0;
        for _ in 0..8 {
            wait(500).await;
            let probes = self.driver.tracker.due(self.driver.now());
            if !probes.is_empty() {
                reads += 1;
                meanwhile(&self.pane, reads);
            }
            let found = vec![agent("codex", CODEX); probes.len()];
            self.driver.applied(probes, Some(found));
        }
        reads
    }
}

/// A picture comes while a read is under way that has found the agent from
/// before it, which still runs.
#[tokio::test(start_paused = true)]
async fn a_read_from_before_a_picture_does_not_keep_the_agent_from_before() {
    let mut steps = Steps::new(crate::observer::feed::EVIDENCE_QUEUE);
    steps.picture();
    steps.read(|_, _| {}).await;
    let shown = |steps: &Steps| {
        let rows = steps.hub.snapshot().rows.into_iter();
        rows.map(|row| row.status.cli.as_str().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(shown(&steps), ["codex"]);

    steps.picture();
    steps.driver.catch_up(None);
    wait(150).await;
    let probes = steps.driver.tracker.due(steps.driver.now());
    assert_eq!(probes.len(), 1);
    wait(5).await;
    steps.picture();
    wait(5).await;
    steps
        .driver
        .applied(probes, Some(vec![agent("codex", CODEX)]));
    assert_eq!(shown(&steps), ["codex"]);
    assert_eq!(steps.probe.waits(), 1);
    let claude = agent("claude-code", CLAUDE);
    steps.probe.set(root(1), claude.clone());
    for _ in 0..20 {
        wait(100).await;
        let probes = steps.driver.tracker.due(steps.driver.now());
        let found = vec![claude.clone(); probes.len()];
        steps.driver.applied(probes, Some(found));
    }
    assert_eq!(shown(&steps), ["claude-code"]);
    assert_eq!(steps.probe.waits(), 1);
}

/// The agent is stopped, and another program started after it, while a read that
/// still found the agent is under way. The prompt between them makes the row
/// stale, wherever the evidence waits and whatever stands for it. With no prompt
/// but the one from before the agent, that program is the agent's own; while all
/// of that has room, no read looks at it.
#[tokio::test(start_paused = true)]
async fn a_prompt_counts_whatever_finds_no_room_after_it() {
    let queue = crate::observer::feed::EVIDENCE_QUEUE;
    for queued in [0].into_iter().chain(queue - 4..=queue) {
        for (prompt, picture) in [(true, false), (true, true), (false, false), (false, true)] {
            let mut steps = Steps::new(queue);
            steps.pane.output(b"\x1b]133;C\x07\x1b]133;A\x07");
            steps.picture();
            steps.read(|_, _| {}).await;
            // Enter in the agent asks for a read.
            steps.pane.submitted_lines(1);
            steps.driver.catch_up(None);
            wait(150).await;
            let probes = steps.driver.tracker.due(steps.driver.now());
            assert_eq!(probes.len(), 1);
            wait(5).await;
            let noisy = steps
                .feed
                .attach(SessionId::new(9), &SessionMeta::local(), Some(root(9)))
                .unwrap();
            for _ in 0..queued {
                noisy.submitted_lines(1);
            }
            if prompt {
                steps.pane.output(b"\x1b]133;A\x07");
            }
            steps.pane.submitted_lines(1);
            steps.pane.output(b"\x1b]133;C\x07");
            if picture {
                steps.picture();
            }
            wait(5).await;
            let found = vec![agent("codex", CODEX)];
            steps.driver.applied(probes, Some(found));
            for _ in 0..600 {
                wait(100).await;
                let probes = steps.driver.tracker.due(steps.driver.now());
                let found = vec![ForegroundRead::OtherProcess; probes.len()];
                steps.driver.applied(probes, Some(found));
            }
            let rows = steps.hub.snapshot().rows.into_iter();
            let rows: Vec<_> = rows
                .map(|row| (row.status.cli.as_str().to_owned(), row.status.stale))
                .collect();
            assert_eq!(
                (rows, steps.probe.waits()),
                (vec![("codex".to_owned(), prompt)], 1),
                "{queued} queued before, prompt: {prompt}, picture: {picture}"
            );
        }
    }
}

/// Enter comes after the picture of a prompt, while a read is under way: the
/// read decides nothing before the line is known, wherever that waits. Only a
/// line that found room after the first read changes nothing, as in any pane.
#[tokio::test(start_paused = true)]
async fn a_read_decides_after_all_that_came_before_it() {
    for (lines, at) in [(1, 1), (2, 1), (2, 2)] {
        let mut steps = Steps::new(1);
        steps.picture();
        steps.driver.catch_up(None);
        let enter = |pane: &PaneFeed, read| {
            if read == at {
                pane.submitted_lines(lines);
            }
        };
        assert!(steps.read(enter).await > 2);
        assert_eq!(steps.hub.snapshot().rows, [], "{lines} lines, read {at}");
        assert_eq!(steps.probe.waits(), 0);
    }
}

/// The claim of a pane and its first items can both come right before those are
/// taken off the queue.
#[tokio::test(start_paused = true)]
async fn the_first_items_of_a_pane_count_when_its_claim_is_still_queued() {
    let mut steps = Steps::new(2);
    steps.pane.submitted_lines(1);
    steps.pane.output(b"\x1b[?1049h");
    steps.driver.catch_up(None);
    steps.read(|_, _| ()).await;
    assert_eq!(steps.hub.snapshot().rows.len(), 1);
}

/// The task counts the queue, a report finds room there, and the pane's next
/// one waits beside it before the task takes that.
#[tokio::test(start_paused = true)]
async fn an_older_status_report_does_not_undo_a_newer_one() {
    let mut steps = Steps::new(1);
    steps.picture();
    steps.driver.catch_up(None);
    steps.read(|_, _| ()).await;
    steps
        .pane
        .output(b"\x1b]7501;state=working:app=codex\x1b\\");
    steps.pane.output(b"\x1b]7501;state=idle:app=codex\x1b\\");
    let older = steps.driver.queues.evidence.try_recv().unwrap();
    steps.driver.catch_up(None);
    steps.driver.observed(older);
    assert_eq!(steps.hub.snapshot().rows[0].status.activity, Activity::Idle);
}

/// A run's last report counts although it found no room and the run says
/// nothing more, and an older one that is still queued does not undo it.
#[tokio::test(start_paused = true)]
async fn the_last_status_report_counts_when_the_queue_was_full() {
    let world = World::with_capacity(2);
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
    pane.output(b"\x1b]7501;state=idle:app=codex\x1b\\");
    pane.output(b"\x1b]7501;state=idle:app=codex\x1b\\");
    pane.output(b"\x1b]7501;state=working:app=codex\x1b\\");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Working));
    // One the run refuses, as another product's, undoes none before it.
    pane.output(b"\x1b]7501;state=working:app=codex\x1b\\");
    pane.output(b"\x1b]7501;state=idle:app=codex\x1b\\");
    pane.output(b"\x1b]7501;state=working:app=claude-code\x1b\\");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Idle));
}

/// A session that fell behind is painted anew while its agent runs: the same
/// row and the same exit wait.
#[tokio::test(start_paused = true)]
async fn a_picture_keeps_the_run_it_shows() {
    let world = World::new();
    let pane = world.attach(1);
    starts(&world, &pane, 1, "claude-code", CLAUDE);
    wait(3000).await;
    let row = |world: &World| world.hub.snapshot().rows;
    let before = row(&world);
    assert_eq!((before.len(), world.probe.waits()), (1, 1));
    // One picture with its modes, and one that has none.
    for picture in [b"\x1b[?1049h".as_slice(), b"$ "] {
        pane.repaint(&Repaint::Start { fresh: false });
        pane.repaint(&Repaint::Bytes(picture.to_vec()));
        pane.repaint(&Repaint::End { same: false });
        wait(3000).await;
        assert_eq!((row(&world), world.probe.waits()), (before.clone(), 1));
    }
}

/// While the observer was behind, another agent took the place of the one that
/// is listed, which still runs. The modes of the picture are the new one's,
/// unless a line came after them.
#[tokio::test(start_paused = true)]
async fn a_picture_shows_the_agent_that_took_the_place_of_another() {
    for (modes, enter, listed) in [
        (true, false, true),
        (true, true, false),
        (false, false, false),
    ] {
        let world = World::new();
        let pane = world.attach(1);
        let paint = |fresh, picture: &[u8]| {
            pane.repaint(&Repaint::Start { fresh });
            pane.repaint(&Repaint::Bytes(picture.to_vec()));
            pane.repaint(&Repaint::End { same: false });
        };
        world.probe.set(root(1), agent("claude-code", CLAUDE));
        paint(true, b"\x1b[?1049h\x1b[?2004h");
        wait(3000).await;
        assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
        assert_eq!(world.probe.waits(), 1);

        world.probe.set(root(1), agent("codex", CODEX));
        let picture: &[u8] = if modes {
            b"\x1b[?1049h\x1b[?2004hcodex"
        } else {
            b"codex"
        };
        paint(false, picture);
        if enter {
            pane.submitted_lines(1);
        }
        wait(3000).await;
        let codex = || Some("codex".to_owned());
        assert_eq!(
            (world.shown(1), world.badge(1), world.probe.waits()),
            (
                listed.then(codex).flatten(),
                (!listed).then(codex).flatten(),
                usize::from(listed)
            ),
            "modes: {modes}, Enter after them: {enter}"
        );
    }
}

/// The modes of a picture count until the next picture, or until a line that
/// found no room in the queue, also while an agent is still listed.
#[tokio::test(start_paused = true)]
async fn a_later_picture_or_a_lost_line_outdates_the_modes_of_a_picture() {
    for lost_line in [true, false] {
        let world = World::new();
        let noisy = world.attach(9);
        let pane = world.attach(1);
        let paint = |picture: &[u8]| {
            pane.repaint(&Repaint::Start { fresh: false });
            pane.repaint(&Repaint::Bytes(picture.to_vec()));
            pane.repaint(&Repaint::End { same: false });
        };
        world.probe.set(root(1), agent("claude-code", CLAUDE));
        paint(b"\x1b[?1049h\x1b[?2004h");
        wait(3000).await;
        assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
        // The agent was stopped, and the shell's line editor is in front.
        paint(b"$ \x1b[?2004h");
        wait(10).await;
        if lost_line {
            for _ in 0..crate::observer::feed::EVIDENCE_QUEUE {
                noisy.submitted_lines(1);
            }
            pane.submitted_lines(1);
        } else {
            paint(b"working");
        }
        world.probe.set(root(1), agent("codex", CODEX));
        wait(3000).await;
        assert_eq!(world.shown(1), None, "lost line: {lost_line}");
        assert_eq!(world.badge(1).as_deref(), Some("codex"));
        assert_eq!(world.probe.waits(), 0, "lost line: {lost_line}");
    }
}

/// The same when the evidence of the new agent finds no room in the queue.
#[tokio::test(start_paused = true)]
async fn a_full_queue_loses_no_agent_that_took_the_place_of_another() {
    let queue = crate::observer::feed::EVIDENCE_QUEUE;
    for queued in [0].into_iter().chain(queue - 5..=queue) {
        for own in [true, false] {
            let world = World::new();
            let noisy = world.attach(9);
            let pane = world.attach(1);
            starts(&world, &pane, 1, "claude-code", CLAUDE);
            wait(3000).await;
            assert_eq!(world.shown(1).as_deref(), Some("claude-code"));

            for _ in 0..queued {
                noisy.submitted_lines(1);
            }
            world.probe.set(root(1), agent("codex", CODEX));
            pane.output(b"\x1b[?1049l\x1b[?2004l");
            pane.output(b"\x1b]133;A\x07");
            pane.submitted_lines(1);
            pane.output(if own {
                b"\x1b]133;C\x07\x1b[?1049h"
            } else {
                b"\x1b]133;C\x07"
            });
            wait(3000).await;
            let codex = || Some("codex".to_owned());
            assert_eq!(
                (world.shown(1), world.badge(1), world.probe.waits()),
                (
                    own.then(codex).flatten(),
                    (!own).then(codex).flatten(),
                    usize::from(own)
                ),
                "{queued} queued before, modes of its own: {own}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_submit_with_no_interactive_evidence_binds_nothing() {
    let world = World::new();
    let pane = world.attach(1);
    pane.submitted_lines(1);
    world.probe.set(root(1), agent("claude-code", CLAUDE));
    pane.output(b"\x1b]133;C\x07");
    wait(3000).await;
    pane.submitted_lines(1);
    wait(3000).await;
    assert_eq!(world.shown(1), None);
}

#[tokio::test(start_paused = true)]
async fn the_task_ends_with_the_feed_and_drops_every_wait() {
    let mut world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    assert_eq!(world.probe.waits(), 1);
    world.feed = None;
    drop(pane);
    (&mut world.task).await.unwrap();
    assert_eq!(world.probe.waits(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_bound_runs_status_reports_set_its_activity() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
    assert_eq!(world.activity(1), Some(Activity::Unknown));
    // Another product's report changes nothing, nor does a child that
    // does not wait.
    pane.output(b"\x1b]7501;state=working:app=claude-code\x1b\\");
    pane.output(b"\x1b]7501;state=working:app=codex:id=w\x1b\\");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Unknown));
    pane.output(b"\x1b]7501;state=working:app=codex\x1b\\");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Working));
    // A root `clear`, as a CLI sends on its way out, makes it unknown
    // again.
    pane.output(b"\x1b]7501;state=clear\x1b\\");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Unknown));
}

impl World {
    /// The run's row.
    fn row(&self, session: u64) -> Option<crate::observer::Observation> {
        self.hub
            .snapshot()
            .rows
            .into_iter()
            .find(|row| row.session == SessionId::new(session.into()))
    }
}

const TRUST: &[u8] = b"\x1b]7501;state=blocked:app=claude-code:kind=permission\x07";

/// A trust question before the process is confirmed and before any mode is
/// on: the row starts at Needs input, and answering it leaves no result.
#[tokio::test(start_paused = true)]
async fn a_report_before_the_run_is_found_is_kept_and_starts_the_row() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    pane.submitted_lines(1);
    // The window of the Enter closes before the CLI is in front.
    wait(3000).await;
    world.probe.set(root(1), agent("claude-code", CLAUDE));
    let mut changes = world.hub.subscribe();
    pane.output(TRUST);
    wait(2000).await;
    assert_eq!(world.activity(1), Some(Activity::NeedsInput));
    let mut first = None;
    while let Some(crate::observer::StreamItem::Change(change)) = changes.try_next() {
        if let crate::observer::ChangeKind::Upsert(row) = change.kind {
            first.get_or_insert(row.status.activity);
        }
    }
    assert_eq!(first, Some(Activity::NeedsInput), "bound, then applied");
    // Claude Code's answer to the trust question.
    pane.output(b"\x1b]7501;state=clear\x07");
    wait(10).await;
    pane.output(b"\x1b]7501;state=idle:app=claude-code\x07");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Idle));
    assert_eq!(world.row(1).unwrap().status.result, None);
}

#[tokio::test(start_paused = true)]
async fn a_report_alone_makes_no_row() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    // A file with a forged report, printed in a shell.
    pane.output(TRUST);
    wait(20_000).await;
    assert_eq!(world.shown(1), None);
    let reads = world.probe.batches();
    assert!(reads > 0, "the report started the check");
    wait(20_000).await;
    assert_eq!(world.probe.batches(), reads, "and the check ended");
}

/// The report names another product than the one in front: it is no
/// evidence for it, and is dropped when it binds.
#[tokio::test(start_paused = true)]
async fn a_report_of_another_product_is_dropped() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    pane.submitted_lines(1);
    world.probe.set(root(1), agent("codex", CODEX));
    pane.output(TRUST);
    wait(3000).await;
    assert_eq!(world.shown(1), None, "no interactive evidence");
    pane.output(b"\x1b[?2004h\x1b[?1049h");
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
    assert_eq!(world.activity(1), Some(Activity::Unknown));
    // Once bound, another product's reports do not reach the records.
    pane.output(b"\x1b]7501;state=working:app=codex\x07");
    pane.output(TRUST);
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Working));
    assert_eq!(pane.status().records().app(), Some("codex"));
}

#[tokio::test(start_paused = true)]
async fn working_and_idle_in_one_chunk_are_one_finished_turn() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    let mut changes = world.hub.subscribe();
    pane.output(b"\x1b]7501;state=working:app=codex\x07\x1b]7501;state=idle:app=codex\x07");
    wait(10).await;
    let mut seen = Vec::new();
    while let Some(crate::observer::StreamItem::Change(change)) = changes.try_next() {
        if let crate::observer::ChangeKind::Upsert(row) = change.kind {
            seen.push((row.status.activity, row.status.result));
        }
    }
    assert_eq!(
        seen,
        [
            (Activity::Working, None),
            (Activity::Idle, Some(TurnResult::Unconfirmed))
        ],
        "every change is published, in order"
    );
}

/// The sessions of #1181 as real CLIs wrote them to a terminal that answered
/// the query: each chunk at its time, the user's Enters from the recording's
/// marks, and what the status was from which second on.
const TRUTH: &str =
    include_str!("../../../../tauminus-agents/tests/fixtures/recordings/truth.json");

enum Replayed {
    Output(String),
    Enter,
    Exit,
}

/// The row over time: `None` once it is gone or before it shows.
type Timeline = Vec<(f64, Option<Activity>)>;

async fn replay(cli: &str, recording: &str) -> Timeline {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    let start = tokio::time::Instant::now();

    let mut lines = recording.lines();
    let meta: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
    let mut events: Vec<(f64, Replayed)> = lines
        .map(|line| {
            let (at, output): (f64, String) = serde_json::from_str(line).unwrap();
            (at, Replayed::Output(output))
        })
        .collect();
    for mark in meta["meta"]["marks"].as_array().unwrap() {
        let at = mark[0].as_f64().unwrap();
        let name = mark[1].as_str().unwrap();
        if ["submit", "approve", "deny", "trust-answered"]
            .iter()
            .any(|entered| name.ends_with(entered))
        {
            events.push((at, Replayed::Enter));
        } else if name == "exit" {
            events.push((at, Replayed::Exit));
        }
    }
    events.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut changes = world.hub.subscribe();
    let timeline = tokio::spawn(async move {
        let mut timeline = Timeline::new();
        while let Some(item) = changes.next().await {
            let crate::observer::StreamItem::Change(change) = item else {
                panic!("the replay fell behind");
            };
            let at = start.elapsed().as_secs_f64();
            match change.kind {
                crate::observer::ChangeKind::Upsert(row) => {
                    timeline.push((at, Some(row.status.activity)));
                }
                crate::observer::ChangeKind::Removed(_) => {
                    timeline.push((at, None));
                    break;
                }
                crate::observer::ChangeKind::Badge { .. } => {}
            }
        }
        timeline
    });

    // The user types the CLI's name.
    pane.submitted_lines(1);
    world.probe.set(root(1), agent(cli, CODEX));
    for (at, event) in events {
        tokio::time::sleep_until(start + Duration::from_secs_f64(at)).await;
        match event {
            Replayed::Output(output) => {
                pane.output(output.as_bytes());
            }
            Replayed::Enter => pane.submitted_lines(1),
            Replayed::Exit => {
                world.probe.set(root(1), ForegroundRead::NoForeground);
                world.probe.exit(identity(CODEX));
            }
        }
    }
    wait(5000).await;
    timeline.await.unwrap()
}

#[tokio::test(start_paused = true)]
async fn the_recorded_clis_miss_no_prompt_and_end_no_turn_early() {
    let truth: serde_json::Value = serde_json::from_str(TRUTH).unwrap();
    for (cli, name, recording) in [
        (
            "claude-code",
            "claude-answer",
            include_str!(
                "../../../../tauminus-agents/tests/fixtures/recordings/claude-answer.jsonl"
            ),
        ),
        (
            "codex",
            "codex-answer",
            include_str!(
                "../../../../tauminus-agents/tests/fixtures/recordings/codex-answer.jsonl"
            ),
        ),
        (
            "opencode",
            "opencode-answer",
            include_str!(
                "../../../../tauminus-agents/tests/fixtures/recordings/opencode-answer.jsonl"
            ),
        ),
    ] {
        let timeline = replay(cli, recording).await;
        // What the row shows at `at`.
        let shows = |at: f64| {
            timeline
                .iter()
                .take_while(|(changed, _)| *changed <= at)
                .last()
                .and_then(|&(_, activity)| activity)
        };
        // Every activity the row shows between `from` and `to`.
        let during = |from: f64, to: f64| {
            let mut seen = vec![shows(from)];
            seen.extend(
                timeline
                    .iter()
                    .filter(|(changed, _)| *changed > from && *changed <= to)
                    .map(|&(_, activity)| activity),
            );
            seen
        };
        let steps: Vec<(f64, &str)> = truth[name]["truth"]
            .as_array()
            .unwrap()
            .iter()
            .map(|step| (step[0].as_f64().unwrap(), step[1].as_str().unwrap()))
            .collect();
        for pair in steps.windows(2) {
            let ((from, word), (until, _)) = (pair[0], pair[1]);
            let context = format!("{name}: {word} from {from} s\n{timeline:?}");
            match word {
                "needs input" => assert!(
                    during(from - 0.5, from + 2.0).contains(&Some(Activity::NeedsInput)),
                    "a missed prompt, {context}"
                ),
                "idle" => assert!(
                    during(from - 0.5, (from + 2.5).min(until))
                        .iter()
                        .any(|seen| !matches!(
                            seen,
                            Some(Activity::Working | Activity::NeedsInput)
                        )),
                    "a turn that did not end, {context}"
                ),
                "working" => {}
                other => panic!("{other}"),
            }
            if word != "idle" {
                // From when the row can have followed until just before the
                // next step, a turn or a question is on.
                for seen in during(from + 1.0, until - 0.5) {
                    let running = matches!(seen, Some(Activity::Working | Activity::NeedsInput));
                    assert!(running, "a turn ended early, {context}");
                }
            }
        }
        assert_eq!(shows(f64::MAX), None, "{name}: the row goes with the CLI");
    }
}

/// A new generation starts with no reports: the next CLI in the pane does
/// not get what the last one said.
#[tokio::test(start_paused = true)]
async fn the_reports_go_with_the_run() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    pane.output(b"\x1b]7501;state=blocked:app=codex\x07");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::NeedsInput));
    world.probe.set(root(1), ForegroundRead::NoForeground);
    world.probe.exit(identity(CODEX));
    wait(3000).await;
    assert_eq!(world.shown(1), None);
    assert_eq!(pane.status().records().app(), None);
    // The shell is back at its prompt, with the CLI's modes off.
    pane.output(b"\x1b[?1049l\x1b[?2004l\x1b]133;D\x07");
    starts(&world, &pane, 1, "codex", CODEX + 1);
    wait(3000).await;
    assert_eq!(world.activity(1), Some(Activity::Unknown));
}

/// Changes past the eight that wait are a gap in the run's state: the turn
/// end after it counts as a new result, though it repeats the one shown.
#[tokio::test(start_paused = true)]
async fn lost_changes_mark_a_gap_in_the_observed_runs_state() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    let turn = "\x1b]7501;state=working:app=codex\x07\x1b]7501;state=done:app=codex\x07";
    // Four turns fill the queue; of the fifth only the end is kept.
    pane.output(turn.repeat(5).as_bytes());
    wait(10).await;
    // No row says how many results there were, so the run's state is read.
    let serial = {
        let state = world.hub.lock();
        let run = state.panes[&SessionId::new(1)].run.as_ref().unwrap();
        run.state.unwrap().result_serial()
    };
    assert_eq!(serial, 5);
}

fn results(
    changes: &mut crate::observer::ObservationStream,
) -> Vec<(Activity, Option<TurnResult>)> {
    let mut seen = Vec::new();
    while let Some(crate::observer::StreamItem::Change(change)) = changes.try_next() {
        if let crate::observer::ChangeKind::Upsert(row) = change.kind {
            seen.push((row.status.activity, row.status.result));
        }
    }
    seen
}

#[tokio::test(start_paused = true)]
async fn a_done_printed_before_the_prompt_returns_still_reaches_the_run() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    pane.output(b"\x1b]7501;state=working:app=codex\x07");
    wait(10).await;
    let mut changes = world.hub.subscribe();
    pane.output(b"\x1b]7501;state=done:app=codex\x07\x1b]133;D;0\x07");
    wait(10).await;
    assert_eq!(
        results(&mut changes),
        [(Activity::Idle, Some(TurnResult::Completed))]
    );
}

#[tokio::test(start_paused = true)]
async fn a_done_of_a_command_that_ended_with_no_run_reaches_no_later_run() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    pane.output(b"\x1b]7501;state=done:app=codex\x07\x1b]133;D;0\x07");
    wait(3000).await;
    let mut changes = world.hub.subscribe();
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    let seen = results(&mut changes);
    assert!(!seen.is_empty(), "the run is found");
    assert!(seen.iter().all(|(_, result)| result.is_none()), "{seen:?}");
}

/// A reader the fake screen model made: the CLI, where its signals go and
/// how often it ended.
struct Made {
    cli: String,
    signals: mpsc::Sender<PaneSignal>,
    tap: Arc<FakeTap>,
}

#[derive(Default)]
struct FakeTap {
    ended: AtomicUsize,
}

impl OutputTap for FakeTap {
    fn output(&self, _: &[u8]) {}
    fn resize(&self, _: TerminalSize) {}
    fn end(&self) {
        self.ended.fetch_add(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct Readers(Mutex<Vec<Made>>);

impl ScreenModel for Readers {
    fn watch(
        &self,
        _: &HostRef,
        _: &str,
        _: TerminalSize,
        _: mpsc::Sender<PaneSignal>,
        _: Arc<crate::pane_status::PaneStatus>,
    ) -> Arc<dyn OutputTap> {
        unreachable!("an observed pane is read from a checkpoint")
    }

    fn read(
        &self,
        _: &HostRef,
        agent: &str,
        _: ScreenCheckpoint,
        signals: mpsc::Sender<PaneSignal>,
    ) -> Arc<dyn OutputTap> {
        let tap = Arc::<FakeTap>::default();
        self.0.lock().unwrap().push(Made {
            cli: agent.to_owned(),
            signals,
            tap: Arc::clone(&tap),
        });
        tap
    }
}

impl Readers {
    fn made(&self) -> usize {
        self.0.lock().unwrap().len()
    }

    fn ended(&self, at: usize) -> usize {
        self.0.lock().unwrap()[at].tap.ended.load(Ordering::Relaxed)
    }

    /// What reader `at` says.
    async fn says(&self, at: usize, seq: u64, report: ScreenReport) {
        let signals = self.0.lock().unwrap()[at].signals.clone();
        let stamp = Stamp {
            seq,
            at: HostTime(seq),
        };
        let signal = PaneSignal::Evidence {
            evidence: Evidence::Screen(stamp, report),
            rule: Some(RuleRef {
                agent: "claude-code".into(),
                version: "1".into(),
                rule: format!("rule-{seq}"),
                overridden: false,
            }),
        };
        // A reader that ended is heard by nobody.
        let _ = signals.send(signal).await;
        wait(10).await;
    }

    async fn loses_output(&self, at: usize) {
        let signals = self.0.lock().unwrap()[at].signals.clone();
        signals.send(PaneSignal::Gap).await.unwrap();
    }
}

/// The session's pump, as far as readers go: it makes the one asked for.
fn pump(pane: &PaneFeed) {
    if let Some((number, make)) = pane.screen().take_wanted() {
        let from = ScreenCheckpoint {
            size: TerminalSize::default(),
            restored_text: None,
            contents: Vec::new(),
            title: String::new(),
            progress: String::new(),
        };
        pane.screen().install(number, make(from));
    }
}

/// A world that reads screens, with a Claude Code run bound in pane 1.
async fn read_world() -> (World, Arc<Readers>, Arc<PaneFeed>) {
    let readers = Arc::new(Readers::default());
    let world = World::reading(Arc::clone(&readers) as Arc<dyn ScreenModel>);
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "claude-code", CLAUDE);
    wait(3000).await;
    pump(&pane);
    (world, readers, pane)
}

fn row(world: &World) -> crate::observer::RunStatus {
    world.hub.snapshot().rows.remove(0).status
}

#[tokio::test(start_paused = true)]
async fn a_bound_run_is_read_and_its_reader_goes_with_it() {
    let (world, readers, pane) = read_world().await;
    assert_eq!(readers.made(), 1);
    assert_eq!(readers.0.lock().unwrap()[0].cli, "claude-code");
    readers.says(0, 1, ScreenReport::Working).await;
    let shown = row(&world);
    assert_eq!(
        (shown.activity, shown.source),
        (Activity::Working, Some(Source::Screen))
    );
    assert_eq!(shown.rule.unwrap().rule, "rule-1");
    // A turn the screen saw end has no result of its own.
    readers.says(0, 2, ScreenReport::Idle).await;
    let shown = row(&world);
    assert_eq!(
        (shown.activity, shown.result),
        (Activity::Idle, Some(TurnResult::Unconfirmed))
    );

    // Another process replaces the run: another reader, the old one unheard.
    world.probe.set(root(1), agent("codex", CODEX));
    pane.output(b"\x1b]133;D\x07\x1b]133;C\x07\x1b[?1049l\x1b[?1049h");
    world.probe.exit(identity(CLAUDE));
    wait(3000).await;
    pump(&pane);
    assert_eq!(readers.ended(0), 1);
    assert_eq!(readers.made(), 2);
    assert_eq!(readers.0.lock().unwrap()[1].cli, "codex");
    readers.says(0, 3, ScreenReport::Working).await;
    assert_eq!(row(&world).activity, Activity::Unknown);

    world.end(1);
    wait(10).await;
    assert_eq!(readers.ended(1), 1, "the pane closed");
}

#[tokio::test(start_paused = true)]
async fn a_run_that_reports_itself_is_not_read() {
    let (world, readers, pane) = read_world().await;
    readers.says(0, 1, ScreenReport::NeedsInput(None)).await;
    assert_eq!(row(&world).activity, Activity::NeedsInput);
    pane.output(b"\x1b]7501;state=working:app=claude-code\x07");
    wait(10).await;
    pump(&pane);
    assert_eq!(readers.ended(0), 1);
    assert_eq!(readers.made(), 1);
    let shown = row(&world);
    assert_eq!(
        (shown.activity, shown.source, shown.rule),
        (Activity::Working, Some(Source::Osc7501), None)
    );
    pane.output(b"\x1b]7501;state=clear\x07");
    wait(1100).await;
    pump(&pane);
    assert_eq!(readers.made(), 2);
}

/// Claude Code's `/exit`: its own lines go, and the trust question answered
/// before them is the last thing on the screen until the exit is heard.
#[tokio::test(start_paused = true)]
async fn a_screen_is_not_read_while_the_program_that_said_clear_exits() {
    let (world, readers, pane) = read_world().await;
    pane.output(b"\x1b]7501;state=idle:app=claude-code\x07");
    wait(10).await;
    pane.output(b"\x1b]7501;state=clear\x07");
    wait(900).await;
    pump(&pane);
    assert_eq!(readers.made(), 1);
    assert_eq!(row(&world).activity, Activity::Unknown);
    world.probe.set(root(1), ForegroundRead::NoForeground);
    world.probe.exit(identity(CLAUDE));
    wait(3000).await;
    pump(&pane);
    assert_eq!(readers.made(), 1);
    assert_eq!(world.shown(1), None);
}

/// The two reports reach the task in one turn or in two: the prompt still on
/// the screen shows again, though the old reader already told of it.
#[tokio::test(start_paused = true)]
async fn a_prompt_shows_again_after_the_program_withdraws_its_report() {
    const WORKING: &str = "\x1b]7501;state=working:app=claude-code\x07";
    const CLEAR: &str = "\x1b]7501;state=clear\x07";
    let prompt = ScreenReport::NeedsInput(None);
    for chunks in [
        vec![[WORKING, CLEAR].concat()],
        vec![WORKING.into(), CLEAR.into()],
    ] {
        let (world, readers, pane) = read_world().await;
        readers.says(0, 1, prompt).await;
        for chunk in &chunks {
            pane.output(chunk.as_bytes());
            wait(10).await;
        }
        wait(1100).await;
        pump(&pane);
        assert_eq!((readers.made(), readers.ended(0)), (2, 1), "{chunks:?}");
        readers.says(1, 2, prompt).await;
        wait(60_000).await;
        let shown = row(&world);
        assert_eq!(
            (shown.activity, shown.source),
            (Activity::NeedsInput, Some(Source::Screen)),
            "{chunks:?}"
        );
        assert_eq!(shown.rule.unwrap().rule, "rule-2");
    }
}

#[tokio::test(start_paused = true)]
async fn a_release_of_nothing_keeps_the_reader_and_its_prompt() {
    let (world, readers, pane) = read_world().await;
    readers.says(0, 1, ScreenReport::NeedsInput(None)).await;
    pane.output(b"\x1b]7501;state=clear\x07");
    wait(10).await;
    pump(&pane);
    assert_eq!((readers.made(), readers.ended(0)), (1, 0));
    let shown = row(&world);
    assert_eq!(
        (shown.activity, shown.source),
        (Activity::NeedsInput, Some(Source::Screen))
    );
}

#[tokio::test(start_paused = true)]
async fn a_reader_that_lost_output_is_replaced_after_a_wait() {
    let (_world, readers, pane) = read_world().await;
    readers.loses_output(0).await;
    wait(900).await;
    pump(&pane);
    assert_eq!((readers.made(), readers.ended(0)), (1, 1));
    wait(200).await;
    pump(&pane);
    assert_eq!((readers.made(), readers.ended(0)), (2, 1));
}

/// The lost output may hold a question, so the status from before it lets no
/// automatic input through until the screen is read again.
#[tokio::test(start_paused = true)]
async fn a_screen_that_lost_output_takes_no_automatic_input_until_read_again() {
    let (world, readers, pane) = read_world().await;
    let gate = || world.hub.gate_input(SessionId::new(1));
    assert_eq!(gate(), Err(Refusal::Unknown));
    readers.says(0, 1, ScreenReport::Working).await;
    assert_eq!(gate(), Ok(()));
    readers.loses_output(0).await;
    wait(10).await;
    assert_eq!(gate(), Err(Refusal::Stale));
    wait(1100).await;
    pump(&pane);
    assert_eq!(gate(), Err(Refusal::Stale));
    readers.says(1, 2, ScreenReport::Working).await;
    assert_eq!(gate(), Ok(()));
    // A program that reports itself needs its screen no more.
    readers.loses_output(1).await;
    wait(10).await;
    pane.output(b"\x1b]7501;state=idle:app=claude-code\x07");
    wait(10).await;
    assert_eq!(gate(), Ok(()));
}

#[tokio::test(start_paused = true)]
async fn a_one_shot_run_has_no_reader() {
    let readers = Arc::new(Readers::default());
    let world = World::reading(Arc::clone(&readers) as Arc<dyn ScreenModel>);
    let pane = world.attach(1);
    wait(3000).await;
    pane.submitted_lines(1);
    // The fake counts a process as alive only once it was read as a
    // candidate; without this a run bound by mistake would be refused.
    world.probe.set(root(1), agent("claude-code", CLAUDE));
    let one_shot = ForegroundRead::OneShot(Candidate {
        cli: CliId::new("claude-code").unwrap(),
        process: identity(CLAUDE),
    });
    world.probe.set(root(1), one_shot);
    pane.output(b"\x1b[?2004h\x1b[?1049h");
    wait(5000).await;
    pump(&pane);
    assert_eq!(world.shown(1), None);
    assert_eq!(readers.made(), 0);
}

/// An SSH shell attaches: there is no process of its to read.
fn follows(world: &World, session: u64) -> Arc<PaneFeed> {
    world
        .feed()
        .attach(
            SessionId::new(session.into()),
            &SessionMeta::of(SessionKind::Ssh),
            None,
        )
        .unwrap()
}

/// The program in the pane prints one OSC 7501 report.
fn says(pane: &PaneFeed, pairs: &str) {
    pane.output(format!("\x1b]7501;{pairs}\x07").as_bytes());
}

#[tokio::test(start_paused = true)]
async fn two_ssh_panes_with_the_same_cli_stay_two_rows_and_nothing_is_read() {
    let readers = Arc::new(Readers::default());
    let world = World::reading(Arc::clone(&readers) as Arc<dyn ScreenModel>);
    let first = follows(&world, 1);
    let second = follows(&world, 2);
    says(&first, "state=working:app=claude-code");
    says(&second, "state=blocked:kind=permission:app=claude-code");
    wait(60_000).await;
    assert_eq!(world.activity(1), Some(Activity::Working));
    assert_eq!(world.activity(2), Some(Activity::NeedsInput));
    assert_ne!(world.row(1).unwrap().id, world.row(2).unwrap().id);
    assert_eq!(world.probe.batches(), 0, "no process probe");
    assert_eq!(world.probe.waits(), 0, "no exit wait");
    assert_eq!(readers.made(), 0, "no screen reader");

    world.end(1);
    wait(10).await;
    assert_eq!(world.shown(1), None);
    assert_eq!(world.hub.detector(SessionId::new(1)), None);
    assert_eq!(world.shown(2).as_deref(), Some("claude-code"));
}

/// A probe whose read returns only once the test drops the sender.
struct Stuck(Mutex<std::sync::mpsc::Receiver<()>>);

impl ForegroundProbe for Stuck {
    fn capability(&self) -> ObserverCapability {
        ObserverCapability::Supported
    }

    fn read(&self, _: &[ProbeRoot]) -> Vec<ForegroundRead> {
        let _ = self.0.lock().unwrap().recv();
        Vec::new()
    }

    fn watch_exit(
        &self,
        _: crate::ports::ProcessIdentity,
        _: crate::ports::ExitCallback,
    ) -> Result<Box<dyn crate::ports::ExitWatch>, crate::ports::ExitWatchError> {
        Err(crate::ports::ExitWatchError::Gone)
    }
}

#[tokio::test(start_paused = true)]
async fn a_silent_clear_ends_the_run_while_another_probe_never_returns() {
    let hub = Arc::new(ObservationHub::new(ObserverMode::Passive));
    hub.register_backend(HostRef::Local, ObserverCapability::Supported);
    let (feed, queues) = Feed::new(Arc::clone(&hub));
    let (release, stuck) = std::sync::mpsc::channel();
    let probe = Arc::new(Stuck(Mutex::new(stuck)));
    let task = tokio::spawn(Driver::new(Arc::clone(&hub), probe, queues).run());
    let world = World {
        hub,
        probe: Arc::new(FakeProbe::new(ObserverCapability::Supported)),
        feed: Some(feed),
        task,
    };
    // A local pane whose attach read never comes back.
    let _local = world
        .feed()
        .attach(SessionId::new(1), &SessionMeta::local(), Some(root(1)))
        .unwrap();
    let pane = follows(&world, 2);
    // A blocking thread holds the paused clock: it is moved by hand.
    let pass = async |ms| {
        tokio::time::advance(Duration::from_millis(ms)).await;
        for _ in 0..50 {
            tokio::task::yield_now().await;
        }
    };
    pass(1000).await;
    says(&pane, "state=working:app=claude-code");
    pass(10).await;
    says(&pane, "state=clear");
    pass(10).await;
    assert_eq!(world.activity(2), Some(Activity::Unknown));
    pass(2900).await;
    assert_eq!(world.shown(2).as_deref(), Some("claude-code"));
    pass(200).await;
    assert_eq!(world.shown(2), None);
    drop(release);
}

#[tokio::test(start_paused = true)]
async fn a_clear_after_a_gap_retires_the_replacement_product() {
    let pair = concat!(
        "\x1b]7501;state=working:app=claude-code\x07",
        "\x1b]7501;state=blocked:app=claude-code\x07"
    );
    for kind in [SessionKind::Ssh, SessionKind::Local] {
        for suffix in ["", ":app=codex"] {
            let world = World::new();
            let pane = world
                .feed()
                .attach(SessionId::new(1), &SessionMeta::of(kind), None)
                .unwrap();
            let burst = format!(
                "{}\x1b]7501;state=working:app=codex\x07\x1b]7501;state=clear{suffix}\x07",
                pair.repeat(4)
            );
            pane.output(burst.as_bytes());
            wait(10).await;
            assert_eq!(world.shown(1).as_deref(), Some("codex"));
            assert_eq!(world.activity(1), Some(Activity::Unknown));
            wait(3000).await;
            assert_eq!(world.shown(1), None);

            let stray = format!("{}\x1b]7501;state=clear:app=codex\x07", pair.repeat(5));
            pane.output(stray.as_bytes());
            wait(3100).await;
            assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
            assert_eq!(world.activity(1), Some(Activity::NeedsInput));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn the_arrival_of_idle_decides_whether_a_cleared_result_survives() {
    for kind in [SessionKind::Ssh, SessionKind::Local] {
        for arrival in [2990, 3010] {
            let mut steps = Steps::new(8);
            let pane = steps
                .feed
                .attach(SessionId::new(2), &SessionMeta::of(kind), None)
                .unwrap();
            says(&pane, "state=done:app=claude-code");
            says(&pane, "state=clear");
            steps.driver.catch_up(None);
            let before = steps.hub.snapshot().rows[0].clone();
            assert!(before.unseen());

            tokio::time::advance(Duration::from_millis(arrival)).await;
            says(&pane, "state=idle:app=claude-code");
            tokio::time::advance(Duration::from_millis(3010 - arrival)).await;
            steps.driver.end_due();
            steps.driver.catch_up(None);
            let after = steps.hub.snapshot().rows[0].clone();
            assert_eq!(after.status.activity, Activity::Idle);
            assert_eq!(after.id == before.id, arrival < 3000);
            assert_eq!(after.unseen(), arrival < 3000);
            assert_eq!(after.status.result_serial, u64::from(arrival < 3000));
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_report_after_a_clear_keeps_the_run_and_a_second_clear_adds_no_time() {
    let world = World::new();
    let pane = follows(&world, 1);
    says(&pane, "state=blocked:app=claude-code");
    wait(10).await;
    let id = world.row(1).unwrap().id;
    says(&pane, "state=clear");
    wait(1600).await;
    says(&pane, "state=idle:app=claude-code");
    wait(10_000).await;
    assert_eq!(world.row(1).unwrap().id, id);
    assert_eq!(world.activity(1), Some(Activity::Idle));

    says(&pane, "state=clear");
    wait(2000).await;
    says(&pane, "state=clear");
    wait(1100).await;
    assert_eq!(world.shown(1), None);
}

#[tokio::test(start_paused = true)]
async fn the_return_to_the_prompt_ends_a_followed_run() {
    let world = World::new();
    let pane = follows(&world, 1);
    pane.submitted_lines(1);
    says(&pane, "state=blocked:app=claude-code");
    wait(10).await;
    let first = world.row(1).unwrap().id;
    pane.output(b"\x1b]133;D\x07");
    wait(10).await;
    assert_eq!(world.shown(1), None);

    // The next command's report, behind a return in one batch.
    pane.submitted_lines(1);
    pane.output(b"\x1b]133;D\x07\x1b]7501;state=working:app=codex\x07");
    wait(10).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
    assert_ne!(world.row(1).unwrap().id, first);
}

/// The task has not run yet: the notice from before the return must not take
/// the report of the command after it.
#[tokio::test(start_paused = true)]
async fn a_return_queued_behind_a_notice_keeps_the_next_commands_run() {
    let world = World::new();
    let pane = follows(&world, 1);
    wait(10).await;
    pane.submitted_lines(1);
    says(&pane, "state=working:app=claude-code");
    pane.output(b"\x1b]133;D\x07");
    says(&pane, "state=working:app=codex");
    wait(10).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
}

#[test]
fn two_prompt_returns_keep_each_commands_reports_with_its_own_run() {
    use crate::observer::{ChangeKind, StreamItem};

    for drain_between in [false, true] {
        let mut steps = Steps::new(8);
        let pane = steps
            .feed
            .attach(SessionId::new(2), &SessionMeta::of(SessionKind::Ssh), None)
            .unwrap();
        says(&pane, "state=blocked:kind=permission:app=codex");
        steps.driver.catch_up(None);
        let first = steps.hub.snapshot().rows[0].clone();
        assert_eq!(first.status.activity, Activity::NeedsInput);
        let mut changes = steps.hub.subscribe();

        says(&pane, "state=working:app=codex");
        pane.output(b"\x1b]133;D\x07");
        if drain_between {
            steps.driver.catch_up(None);
        }
        says(&pane, "state=idle:app=codex");
        pane.output(b"\x1b]133;D\x07");
        steps.driver.catch_up(None);

        let mut rows = Vec::new();
        let mut removed = Vec::new();
        while let Some(StreamItem::Change(change)) = changes.try_next() {
            match change.kind {
                ChangeKind::Upsert(row) => {
                    assert_eq!(row.status.result, None);
                    rows.push((row.id, row.status.activity));
                }
                ChangeKind::Removed(id) => removed.push(id),
                ChangeKind::Badge { .. } => {}
            }
        }
        assert_eq!(removed.len(), 2);
        assert_eq!(removed[0], first.id);
        assert_ne!(removed[1], first.id);
        assert_eq!(
            rows,
            [(first.id, Activity::Working), (removed[1], Activity::Idle)]
        );
    }
}

#[test]
fn three_prompt_returns_keep_the_middle_commands_result() {
    use crate::observer::{ChangeKind, StreamItem};

    for drain_between in [false, true] {
        let mut steps = Steps::new(8);
        let pane = steps
            .feed
            .attach(SessionId::new(2), &SessionMeta::of(SessionKind::Ssh), None)
            .unwrap();
        let mut changes = steps.hub.subscribe();
        for state in ["working", "done", "idle"] {
            says(&pane, &format!("state={state}:app=codex"));
            pane.output(b"\x1b]133;D\x07");
            if drain_between {
                steps.driver.catch_up(None);
            }
        }
        steps.driver.catch_up(None);
        let mut rows = Vec::new();
        while let Some(StreamItem::Change(change)) = changes.try_next() {
            if let ChangeKind::Upsert(row) = change.kind {
                rows.push((row.id.get(), row.status.activity, row.status.result));
            }
        }
        assert_eq!(
            rows,
            [
                (1, Activity::Working, None),
                (2, Activity::Idle, Some(TurnResult::Completed)),
                (3, Activity::Idle, None),
            ]
        );
    }
}

#[test]
fn a_full_list_of_ended_commands_marks_the_gap_before_the_latest() {
    use tauminus_domain::osc_status::{MAX_CHANGES, StatusChange};

    use crate::observer::feed::Observed;

    let mut steps = Steps::new(8);
    let pane = steps
        .feed
        .attach(SessionId::new(2), &SessionMeta::of(SessionKind::Ssh), None)
        .unwrap();
    let mut changes = steps.hub.subscribe();
    for command in 0..=MAX_CHANGES {
        let state = if command == MAX_CHANGES - 1 {
            "done"
        } else {
            "working"
        };
        says(&pane, &format!("state={state}:app=codex"));
        pane.output(b"\x1b]133;D\x07");
    }
    let items = steps.driver.waiting(None);
    let mut commands = Vec::new();
    for item in items {
        if let Observed::Cleared {
            command, changes, ..
        } = &item
        {
            commands.push((*command, matches!(changes.first(), Some(StatusChange::Gap))));
        }
        steps.driver.observed(item);
    }
    steps.driver.finish_drain();
    assert_eq!(commands.len(), MAX_CHANGES);
    assert_eq!(commands[0], (0, false));
    assert_eq!(commands[MAX_CHANGES - 1], (MAX_CHANGES as u64, true));
    assert_eq!(
        results(&mut changes),
        vec![(Activity::Working, None); MAX_CHANGES]
    );
}

/// The queue was full at the return to the prompt: the return and the notice
/// wait beside it, so the next command starts a new run even for the same
/// product, and a later report still reaches it.
#[tokio::test(start_paused = true)]
async fn an_owed_return_and_notice_replace_a_followed_run_once_there_is_room() {
    for next in ["codex", "claude-code"] {
        let world = World::with_capacity(2);
        let pane = follows(&world, 1);
        let other = world.attach(2);
        wait(3000).await;
        pane.submitted_lines(1);
        says(&pane, "state=working:app=claude-code");
        wait(10).await;
        let first = world.row(1).unwrap().id;
        fill(&other);
        pane.output(b"\x1b]133;D\x07");
        says(&pane, &format!("state=working:app={next}"));
        wait(10).await;
        let second = world.row(1).unwrap().id;
        assert_ne!(second, first, "{next}");
        assert_eq!(world.shown(1).as_deref(), Some(next));
        assert_eq!(world.activity(1), Some(Activity::Working));

        says(&pane, &format!("state=blocked:app={next}"));
        wait(10).await;
        assert_eq!(world.row(1).unwrap().id, second, "{next}");
        assert_eq!(world.activity(1), Some(Activity::NeedsInput));
    }
}

#[tokio::test(start_paused = true)]
async fn a_local_pane_with_no_root_is_followed() {
    let world = World::new();
    let pane = world
        .feed()
        .attach(SessionId::new(1), &SessionMeta::local(), None)
        .unwrap();
    says(&pane, "state=working:app=claude-code");
    wait(5000).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
    assert_eq!(world.probe.batches(), 0);
}

/// What a holder paints of a session whose last report was `pairs`.
fn paints(pane: &PaneFeed, pairs: &str) {
    let picture = format!("\x1b]7501;state=clear\x07\x1b]7501;{pairs}\x07");
    pane.status().repaint_start();
    pane.status().repaint(picture.as_bytes(), false);
    if pane.status().repaint_end() {
        pane.reported();
    }
}

#[tokio::test(start_paused = true)]
async fn restored_done_stays_seen_when_live_idle_follows_immediately() {
    for app in ["claude-code", "codex"] {
        for delay in [0, 100] {
            for restored in [true, false] {
                let world = World::new();
                let pane = follows(&world, 1);
                pane.status().await_restore(restored);
                let done = format!("state=done:app={app}");
                paints(&pane, &done);
                if delay != 0 {
                    wait(delay).await;
                }
                says(&pane, &format!("state=idle:app={app}"));
                wait(10).await;
                let row = world.row(1).unwrap();
                assert_eq!(row.status.activity, Activity::Idle);
                assert_eq!(row.status.result_serial, 1);
                assert!(!row.unseen(), "{row:?}");
                assert_eq!(row.restored, restored.then_some((0, 1)));

                says(&pane, &format!("state=working:app={app}"));
                says(&pane, &done);
                wait(10).await;
                let next = world.row(1).unwrap();
                assert_eq!(next.id, row.id);
                assert_eq!(next.status.result_serial, 2);
                assert!(next.unseen());
            }
        }
    }
}

#[tokio::test(start_paused = true)]
async fn a_holders_picture_gives_no_new_result() {
    const DONE: &str = "state=done:app=claude-code";
    let world = World::new();
    let pane = follows(&world, 1);
    says(&pane, DONE);
    wait(10).await;
    let row = world.row(1).unwrap();
    assert_eq!(row.status.result_serial, 1);
    paints(&pane, DONE);
    wait(10).await;
    assert_eq!(world.row(1).unwrap(), row, "nothing is published again");

    // Reattached by a new run of the app: the row is there, seen.
    let again = follows(&world, 2);
    paints(&again, DONE);
    wait(10).await;
    let row = world.row(2).unwrap();
    assert!(!row.unseen(), "{row:?}");
}

/// Codex answers its trust question by withdrawing a child, with no root
/// record yet: the row stays. Only a root `clear` takes it.
#[tokio::test(start_paused = true)]
async fn an_answered_trust_question_leaves_the_followed_row_idle() {
    let lines: Vec<&str> =
        include_str!("../../../../tauminus-agents/tests/fixtures/recordings/codex-answer.jsonl")
            .lines()
            .collect();
    let printed = |line: usize| {
        let (_, output): (f64, String) = serde_json::from_str(lines[line - 1]).unwrap();
        output
    };
    let world = World::new();
    let pane = follows(&world, 1);
    pane.output(printed(87).as_bytes());
    wait(4000).await;
    assert_eq!(world.activity(1), Some(Activity::NeedsInput));
    let id = world.row(1).unwrap().id;
    pane.output(printed(88).as_bytes());
    wait(10_000).await;
    let row = world.row(1).unwrap();
    assert_eq!((row.id, row.status.activity), (id, Activity::Idle));
    assert_eq!((row.status.result, row.status.result_serial), (None, 0));

    says(&pane, "state=clear");
    wait(2900).await;
    assert_eq!(world.activity(1), Some(Activity::Unknown));
    wait(200).await;
    assert_eq!(world.shown(1), None);
}

/// A program outside the catalog makes no row, so its report, live or in a
/// holder's picture, leaves the records of the one that does.
#[tokio::test(start_paused = true)]
async fn another_programs_report_cannot_take_a_followed_rows_records() {
    for clear in ["state=clear:app=claude-code", "state=clear"] {
        let world = World::new();
        let pane = follows(&world, 1);
        says(&pane, "state=blocked:app=claude-code");
        wait(10).await;
        says(&pane, "state=working:app=htop");
        paints(&pane, "state=working:app=htop");
        wait(10_000).await;
        assert_eq!(world.activity(1), Some(Activity::NeedsInput), "{clear}");
        assert_eq!(pane.status().records().app(), Some("claude-code"));
        says(&pane, clear);
        wait(10).await;
        assert_eq!(world.activity(1), Some(Activity::Unknown), "{clear}");
        wait(3100).await;
        assert_eq!(world.shown(1), None, "{clear}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_flood_of_reports_of_one_pane_leaves_room_for_the_others() {
    let world = World::with_capacity(4);
    let loud = follows(&world, 1);
    let quiet = follows(&world, 2);
    let mut changes = world.hub.subscribe();
    for turn in 0..1000 {
        let app = ["claude-code", "codex"][turn % 2];
        says(&loud, &format!("state=blocked:app={app}"));
    }
    says(&quiet, "state=blocked:app=claude-code");
    wait(10).await;
    assert_eq!(world.activity(2), Some(Activity::NeedsInput));
    assert_eq!(world.hub.snapshot().rows.len(), 2);
    let mut published = 0;
    while let Some(item) = changes.try_next() {
        assert!(matches!(item, crate::observer::StreamItem::Change(_)));
        published += 1;
    }
    // The records keep a bounded number of changes, so the hub hears as few.
    assert!(published <= 25, "{published}");

    // A later report still gets its notice.
    says(&loud, "state=working:app=codex");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Working));
}

fn link(pane: &PaneFeed, up: bool) {
    pane.link(up);
}

#[tokio::test(start_paused = true)]
async fn a_lost_link_keeps_the_run_stale_and_the_same_session_brings_it_back() {
    let world = World::new();
    let pane = follows(&world, 1);
    says(&pane, "state=blocked:kind=permission:app=claude-code");
    wait(10).await;
    let row = world.row(1).unwrap();

    link(&pane, false);
    wait(600_000).await;
    let lost = world.row(1).unwrap();
    assert_eq!((lost.id, lost.status.stale), (row.id, true));
    assert_eq!(lost.status.activity, Activity::NeedsInput);

    link(&pane, true);
    wait(10).await;
    let back = world.row(1).unwrap();
    assert_eq!((back.id, back.status.stale), (row.id, false));
    assert_eq!(back.status.activity, Activity::NeedsInput);
    assert_eq!(world.hub.snapshot().rows.len(), 1);

    // A new shell is another session, and so another row.
    link(&pane, false);
    let shell = follows(&world, 2);
    says(&shell, "state=working:app=claude-code");
    wait(10).await;
    assert_ne!(world.row(2).unwrap().id, row.id);
    assert!(world.row(1).unwrap().status.stale);

    world.end(1);
    wait(10).await;
    assert_eq!(world.shown(1), None);
}

#[tokio::test(start_paused = true)]
async fn the_clock_of_a_clear_stands_still_while_the_link_is_down() {
    let world = World::new();
    let pane = follows(&world, 1);
    says(&pane, "state=working:app=claude-code");
    wait(10).await;
    says(&pane, "state=clear");
    wait(1000).await;
    link(&pane, false);
    wait(60_000).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
    link(&pane, true);
    wait(1900).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
    wait(200).await;
    assert_eq!(world.shown(1), None);
}

#[tokio::test(start_paused = true)]
async fn a_queued_clear_counts_only_connected_time_across_recovery() {
    for before_loss in [0, 1000] {
        let mut steps = Steps::new(8);
        let pane = steps
            .feed
            .attach(SessionId::new(2), &SessionMeta::of(SessionKind::Ssh), None)
            .unwrap();
        says(&pane, "state=working:app=codex");
        steps.driver.catch_up(None);
        let id = steps.hub.snapshot().rows[0].id;

        says(&pane, "state=clear");
        tokio::time::advance(Duration::from_millis(before_loss)).await;
        link(&pane, false);
        tokio::time::advance(Duration::from_secs(12)).await;
        link(&pane, true);
        tokio::time::advance(Duration::from_millis(10)).await;
        steps.driver.end_due();
        let back = steps.hub.snapshot();
        assert_eq!(back.rows.len(), 1);
        assert_eq!(back.rows[0].id, id);
        assert!(!back.rows[0].status.stale);

        tokio::time::advance(Duration::from_millis(2989 - before_loss)).await;
        steps.driver.end_due();
        assert_eq!(steps.hub.snapshot().rows[0].id, id);
        tokio::time::advance(Duration::from_millis(1)).await;
        steps.driver.end_due();
        assert_eq!(steps.hub.snapshot().rows, []);
    }
}

/// A report still queued when the link dropped: what it shows is last known.
#[tokio::test(start_paused = true)]
async fn a_report_read_after_the_link_dropped_is_stale() {
    let world = World::new();
    let pane = follows(&world, 1);
    wait(10).await;
    says(&pane, "state=working:app=claude-code");
    link(&pane, false);
    wait(10).await;
    assert!(world.row(1).unwrap().status.stale);
}

/// The first screen decision after a kept pane is restored is old news; a later one is new.
#[tokio::test(start_paused = true)]
async fn only_the_first_question_on_a_kept_gemini_screen_is_restored() {
    let readers = Arc::new(Readers::default());
    let world = World::reading(Arc::clone(&readers) as Arc<dyn ScreenModel>);
    assert_eq!(world.hub.snapshot().rows, []);
    let pane = world.attach(1);
    world.probe.set(root(1), agent("gemini-cli", 30));
    pane.status().await_restore(true);
    holder_paints(&pane, format!("{MODES}Allow this command?").as_bytes());
    wait(3000).await;
    pump(&pane);
    let asks = ScreenReport::NeedsInput(None);
    readers.says(0, 1, asks).await;
    let old = world.row(1).unwrap();
    assert_eq!((old.request, old.restored), (1, Some((1, 0))));
    readers.says(0, 2, ScreenReport::Working).await;
    readers.says(0, 3, asks).await;
    let new = world.row(1).unwrap();
    assert_eq!((new.request, new.restored), (2, Some((1, 0))));
}

#[tokio::test(start_paused = true)]
async fn a_submitted_line_makes_the_same_question_new_before_the_first_screen_read() {
    use tauminus_domain::agent_status::InputKind;

    for lines in [0, 1] {
        let readers = Arc::new(Readers::default());
        let world = World::reading(Arc::clone(&readers) as Arc<dyn ScreenModel>);
        let pane = world.attach(1);
        world.probe.set(root(1), agent("gemini-cli", 30));
        let question = "Allow this command?";
        pane.status().await_restore(true);
        holder_paints(&pane, format!("{MODES}{question}").as_bytes());
        pane.status().set_restored_text(1);
        wait(3000).await;
        pane.accepted_input(lines, false);
        pane.status().live_output();
        pane.output(question.as_bytes());
        pump(&pane);
        let asks = ScreenReport::NeedsInput(Some(InputKind::Permission));
        readers.says(0, 1, asks).await;
        let row = world.row(1).unwrap();
        assert_eq!(row.request, 1);
        assert_eq!(row.restored, (lines == 0).then_some((1, 0)));
    }
}

/// The app starts again while an agent runs in a shell its holder kept.
#[tokio::test(start_paused = true)]
async fn a_run_restored_from_a_picture_is_read() {
    let readers = Arc::new(Readers::default());
    let world = World::reading(Arc::clone(&readers) as Arc<dyn ScreenModel>);
    let pane = world.attach(1);
    world.probe.set(root(1), agent("claude-code", CLAUDE));
    for paint in [
        Repaint::Start { fresh: true },
        Repaint::Bytes(b"\x1b[?1049h".to_vec()),
        Repaint::End { same: false },
    ] {
        pane.repaint(&paint);
    }
    wait(3000).await;
    pump(&pane);
    assert_eq!(readers.made(), 1);
    readers.says(0, 1, ScreenReport::Working).await;
    assert_eq!(row(&world).activity, Activity::Working);
}

/// The shell came back to its prompt with another program in front, so the
/// screen is not the listed run's. It is read again once that run is back. The
/// same when the prompt found no room, and a resync tells of it.
#[tokio::test(start_paused = true)]
async fn a_run_left_at_the_prompt_is_not_read_until_it_is_back() {
    for lost in [false, true] {
        let readers = Arc::new(Readers::default());
        let model = Arc::clone(&readers) as Arc<dyn ScreenModel>;
        let world = World::build(8, Some(model));
        let pane = world.attach(1);
        let noisy = world.attach(9);
        wait(3000).await;
        starts(&world, &pane, 1, "claude-code", CLAUDE);
        wait(3000).await;
        pump(&pane);
        readers.says(0, 1, ScreenReport::Working).await;

        world.probe.set(root(1), ForegroundRead::OtherProcess);
        if lost {
            for _ in 0..8 {
                noisy.submitted_lines(1);
            }
        }
        pane.output(b"\x1b]133;A\x07");
        wait(3000).await;
        pump(&pane);
        assert_eq!(world.stale(1), Some(true), "lost: {lost}");
        assert_eq!((readers.made(), readers.ended(0)), (1, 1), "lost: {lost}");
        readers.says(0, 2, ScreenReport::Idle).await;
        assert_eq!(row(&world).activity, Activity::Working);

        world.probe.set(root(1), agent("claude-code", CLAUDE));
        pane.submitted_lines(1);
        wait(3000).await;
        pump(&pane);
        assert_eq!(world.stale(1), Some(false), "lost: {lost}");
        assert_eq!(readers.made(), 2, "lost: {lost}");
        readers.says(1, 3, ScreenReport::Idle).await;
        assert_eq!(row(&world).activity, Activity::Idle);
    }
}

/// The reader can be heard before the queued prompt is taken: the prompt
/// still counts first.
#[tokio::test(start_paused = true)]
async fn a_screen_read_behind_a_queued_prompt_counts_for_nothing() {
    let (world, readers, pane) = read_world().await;
    readers.says(0, 1, ScreenReport::Working).await;
    world.probe.set(root(1), ForegroundRead::OtherProcess);
    let signal = PaneSignal::Evidence {
        evidence: Evidence::Screen(
            Stamp {
                seq: 2,
                at: HostTime(2),
            },
            ScreenReport::NeedsInput(None),
        ),
        rule: None,
    };
    readers.0.lock().unwrap()[0]
        .signals
        .try_send(signal)
        .unwrap();
    pane.output(b"\x1b]133;A\x07");
    wait(10).await;
    assert_eq!(row(&world).activity, Activity::Working);
    // No other reader is made before the read answers.
    pump(&pane);
    assert_eq!((readers.made(), readers.ended(0)), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn only_a_typed_ctrl_z_discards_the_readers_queued_signals() {
    let (world, readers, pane) = read_world().await;
    readers.says(0, 1, ScreenReport::Working).await;
    for bytes in [b"\x1b[200~".as_slice(), b"\x1a", b"\x1b[201~"] {
        let (lines, suspend) = pane.scan_input(bytes);
        pane.accepted_input(lines, suspend);
    }
    wait(10).await;
    assert_eq!(readers.ended(0), 0);
    let signal = PaneSignal::Evidence {
        evidence: Evidence::Screen(
            Stamp {
                seq: 2,
                at: HostTime(2),
            },
            ScreenReport::Idle,
        ),
        rule: None,
    };
    readers.0.lock().unwrap()[0]
        .signals
        .try_send(signal)
        .unwrap();
    let (lines, suspend) = pane.scan_input(b"\x1a");
    pane.accepted_input(lines, suspend);
    wait(10).await;
    assert_eq!(readers.ended(0), 1);
    assert_eq!(row(&world).result_serial, 0);
    wait(500).await;
    pump(&pane);
    assert_eq!(readers.made(), 2);
    readers.says(0, 3, ScreenReport::Idle).await;
    assert_eq!(row(&world).activity, Activity::Working);
}

/// The driver reads both commands' notices after the second program starts.
async fn one_command_then_the_next(next: u32, exits: bool) {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    let old = world.row(1).unwrap().id;
    let mut changes = world.hub.subscribe();
    // No await: the driver takes none of it before all of it is there.
    pane.output(b"\x1b]7501;state=working:app=codex\x07");
    pane.output(b"\x1b]7501;state=done:app=codex\x07\x1b]133;D;0\x07");
    world.probe.set(root(1), agent("codex", next));
    pane.output(b"\x1b]7501;state=blocked:app=codex\x07");
    if exits {
        world.probe.exit(identity(CODEX));
    } else {
        // The old command has finished, but no read has confirmed the next.
        wait(10).await;
        assert_eq!(world.row(1).unwrap().id, old);
        assert_eq!(
            results(&mut changes),
            [
                (Activity::Working, None),
                (Activity::Idle, Some(TurnResult::Completed)),
            ]
        );
    }
    wait(10_000).await;
    let current = world.row(1).unwrap();
    assert_eq!(current.id == old, next == CODEX);
    assert_eq!(current.status.activity, Activity::NeedsInput);
    let mut asked = Vec::new();
    while let Some(crate::observer::StreamItem::Change(change)) = changes.try_next() {
        if let crate::observer::ChangeKind::Upsert(row) = change.kind
            && row.status.activity == Activity::NeedsInput
        {
            asked.push(row.id);
        }
    }
    assert_eq!(asked, [current.id]);
}

#[tokio::test(start_paused = true)]
async fn the_reports_of_one_command_reach_no_later_run() {
    one_command_then_the_next(CODEX + 1, false).await;
}

/// The same when the first process's end is heard before its last reports.
#[tokio::test(start_paused = true)]
async fn an_exit_heard_late_keeps_the_next_commands_reports() {
    one_command_then_the_next(CODEX + 1, true).await;
}

/// Without a new process, a mark the program wrote itself: the read finds the
/// same one and takes what waited, in order.
#[tokio::test(start_paused = true)]
async fn reports_after_a_mark_wait_for_the_read_of_the_same_process() {
    one_command_then_the_next(CODEX, false).await;
}

/// Fills the queue from another pane: nothing more fits until the driver runs.
fn fill(other: &PaneFeed) {
    other.submitted_lines(crate::observer::feed::MAX_SUBMITS);
}

/// A bound run in pane 1 that works, and a quiet pane 2, with room for eight
/// items.
async fn working_and_another() -> (World, Arc<PaneFeed>, Arc<PaneFeed>) {
    let world = World::with_capacity(crate::observer::feed::MAX_SUBMITS);
    let pane = world.attach(1);
    let other = world.attach(2);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    pane.output(b"\x1b]7501;state=working:app=codex\x07");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Working));
    (world, pane, other)
}

#[tokio::test(start_paused = true)]
async fn a_status_with_no_room_reaches_a_quiet_pane() {
    let (world, pane, other) = working_and_another().await;
    fill(&other);
    pane.output(b"\x1b]7501;state=blocked:app=codex\x07");
    wait(30_000).await;
    assert_eq!(world.activity(1), Some(Activity::NeedsInput));
    fill(&other);
    pane.output(b"\x1b]7501;state=clear\x07");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Unknown));
}

#[tokio::test(start_paused = true)]
async fn a_done_cleared_with_no_room_reaches_a_quiet_pane() {
    let (world, pane, other) = working_and_another().await;
    let mut changes = world.hub.subscribe();
    fill(&other);
    pane.output(b"\x1b]7501;state=done:app=codex\x07\x1b]133;D;0\x07");
    wait(30_000).await;
    assert!(
        results(&mut changes).contains(&(Activity::Idle, Some(TurnResult::Completed))),
        "the result"
    );
}

#[tokio::test(start_paused = true)]
async fn a_prompt_with_no_room_ends_the_run_of_a_quiet_pane() {
    let (world, pane, other) = working_and_another().await;
    world.probe.set(root(1), ForegroundRead::NoForeground);
    fill(&other);
    pane.output(b"\x1b]133;D;0\x07");
    wait(30_000).await;
    assert_eq!(world.shown(1), None);
}

/// A trust question owed with lost evidence: the resync starts the pane over
/// and keeps what the records hold.
#[tokio::test(start_paused = true)]
async fn a_resync_keeps_the_reports_of_an_unbound_pane() {
    let world = World::with_capacity(crate::observer::feed::MAX_SUBMITS);
    let pane = world.attach(1);
    let other = world.attach(2);
    wait(3000).await;
    fill(&other);
    pane.submitted_lines(1);
    world.probe.set(root(1), agent("claude-code", CLAUDE));
    pane.output(TRUST);
    wait(30_000).await;
    assert_eq!(world.activity(1), Some(Activity::NeedsInput));
}

#[tokio::test(start_paused = true)]
async fn a_first_primary_prompt_removes_a_startup_report_on_a_followed_pane() {
    let world = World::new();
    let pane = follows(&world, 1);
    says(&pane, "state=blocked:app=claude-code");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::NeedsInput));
    pane.output(b"\x1b]133;A\x07");
    wait(10).await;
    assert_eq!(world.shown(1), None);
}

#[tokio::test(start_paused = true)]
async fn a_normal_d_and_a_in_two_outputs_ends_a_followed_run_once() {
    let world = World::new();
    let pane = follows(&world, 1);
    pane.submitted_lines(1);
    says(&pane, "state=working:app=claude-code");
    wait(10).await;
    let first = world.row(1).unwrap();
    pane.output(b"\x1b]133;D\x07");
    pane.output(b"\x1b]133;A\x07");
    wait(10).await;
    assert_eq!(world.shown(1), None);
    says(&pane, "state=working:app=codex");
    wait(10).await;
    let second = world.row(1).unwrap();
    assert_eq!(second.status.cli.as_str(), "codex");
    assert_eq!(second.generation.get(), first.generation.get() + 1);
}

/// A blocked followed run in pane 1, and a quiet local pane 2, with room for
/// eight items.
async fn blocked_followed_and_another() -> (World, Arc<PaneFeed>, Arc<PaneFeed>) {
    let world = World::with_capacity(crate::observer::feed::MAX_SUBMITS);
    let pane = follows(&world, 1);
    let other = world.attach(2);
    wait(3000).await;
    pane.submitted_lines(1);
    says(&pane, "state=blocked:app=claude-code");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::NeedsInput));
    (world, pane, other)
}

#[tokio::test(start_paused = true)]
async fn a_final_clear_with_no_room_ends_a_followed_run_after_three_seconds() {
    let (world, pane, other) = blocked_followed_and_another().await;
    fill(&other);
    says(&pane, "state=clear");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Unknown));
    wait(2900).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
    wait(200).await;
    assert_eq!(world.shown(1), None);
}

#[tokio::test(start_paused = true)]
async fn a_primary_prompt_with_no_room_ends_a_followed_run_at_once() {
    let (world, pane, other) = blocked_followed_and_another().await;
    fill(&other);
    pane.output(b"\x1b]133;A\x07");
    wait(10).await;
    assert_eq!(world.shown(1), None);
}

#[tokio::test(start_paused = true)]
async fn a_working_report_with_no_room_updates_a_followed_run() {
    let (world, pane, other) = blocked_followed_and_another().await;
    fill(&other);
    says(&pane, "state=working:app=claude-code");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Working));
}

#[tokio::test(start_paused = true)]
async fn a_repaint_of_another_product_replaces_the_followed_run() {
    let world = World::new();
    let pane = follows(&world, 1);
    says(&pane, "state=working:app=claude-code");
    wait(10).await;
    let first = world.row(1).unwrap();
    assert_eq!(first.status.cli.as_str(), "claude-code");
    assert_eq!(first.status.activity, Activity::Working);

    link(&pane, false);
    wait(10).await;
    assert!(world.row(1).unwrap().status.stale);
    link(&pane, true);
    paints(&pane, "state=working:app=codex");
    wait(10).await;
    let second = world.row(1).unwrap();
    assert_ne!(second.id, first.id);
    assert_ne!(second.generation, first.generation);
    assert_eq!(second.status.cli.as_str(), "codex");
    assert_eq!(second.status.activity, Activity::Working);
    assert!(!second.status.stale);

    let mut changes = world.hub.subscribe();
    paints(&pane, "state=working:app=codex");
    wait(10).await;
    assert_eq!(world.row(1).unwrap(), second);
    assert!(
        changes.try_next().is_none(),
        "no change on the same picture"
    );
}

/// What a session does with a holder's picture: the feed reads its modes, and
/// the records take its reports.
fn holder_paints(pane: &PaneFeed, picture: &[u8]) {
    pane.repaint(&Repaint::Start { fresh: false });
    pane.status().repaint_start();
    pane.repaint(&Repaint::Bytes(picture.to_vec()));
    pane.status().repaint(picture, false);
    pane.repaint(&Repaint::End { same: false });
    if pane.status().repaint_end() {
        pane.reported();
    }
}

/// A holder's picture of a program that asks.
fn asking(modes: &str, app: &str) -> Vec<u8> {
    format!("{modes}\x1b]7501;state=clear\x07\x1b]7501;state=blocked:app={app}\x07").into_bytes()
}

const MODES: &str = "\x1b[?1049h\x1b[?2004h";

/// A working Claude was replaced while output was lost. The holder's picture
/// has what the successor asked, and it says nothing more.
async fn successor_asks(next: &str, pid: u32, modes: &str) {
    // The old process's end may be heard before a read finds the new one.
    for heard in [false, true] {
        let world = World::new();
        let pane = world.attach(1);
        wait(3000).await;
        starts(&world, &pane, 1, "claude-code", CLAUDE);
        wait(3000).await;
        pane.output(b"\x1b]7501;state=working:app=claude-code\x07");
        wait(10).await;
        // A first picture, so the Enter that started Claude is behind the
        // next one and its modes count.
        holder_paints(&pane, MODES.as_bytes());
        wait(3000).await;
        assert_eq!(world.activity(1), Some(Activity::Working));
        world.probe.set(root(1), agent(next, pid));
        holder_paints(&pane, &asking(modes, next));
        if heard {
            world.probe.exit(identity(CLAUDE));
        }
        wait(10_000).await;
        assert_eq!(
            (world.shown(1).as_deref(), world.activity(1)),
            (Some(next), Some(Activity::NeedsInput)),
            "old exit heard: {heard}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_claude_in_the_place_of_a_claude_needs_input() {
    successor_asks("claude-code", CLAUDE + 1, MODES).await;
}

#[tokio::test(start_paused = true)]
async fn a_codex_in_the_place_of_a_claude_needs_input() {
    successor_asks("codex", CODEX, MODES).await;
}

#[tokio::test(start_paused = true)]
async fn a_codex_with_no_modes_in_the_place_of_a_claude_needs_input() {
    successor_asks("codex", CODEX, "").await;
}

/// A read that finds the listed run still in front drops what the picture
/// said of another product, so a later run of it starts clean.
#[tokio::test(start_paused = true)]
async fn another_products_picture_is_not_a_later_runs() {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "claude-code", CLAUDE);
    wait(3000).await;
    pane.output(b"\x1b]7501;state=working:app=claude-code\x07");
    wait(10).await;
    holder_paints(&pane, &asking(MODES, "codex"));
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("claude-code"));
    assert_eq!(world.activity(1), Some(Activity::Working));
    // Codex takes over with no idle read between.
    world.probe.exit(identity(CLAUDE));
    pane.output(b"\x1b[?1049l\x1b[?2004l");
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
    assert_eq!(world.activity(1), Some(Activity::Unknown));
}

/// A row published, with its result, or a removal.
#[derive(Debug, PartialEq)]
enum Published {
    Row(Option<TurnResult>),
    Removed,
}

fn endings(changes: &mut crate::observer::ObservationStream) -> Vec<Published> {
    let mut seen = Vec::new();
    while let Some(crate::observer::StreamItem::Change(change)) = changes.try_next() {
        match change.kind {
            crate::observer::ChangeKind::Upsert(row) => {
                seen.push(Published::Row(row.status.result));
            }
            crate::observer::ChangeKind::Removed(_) => seen.push(Published::Removed),
            crate::observer::ChangeKind::Badge { .. } => {}
        }
    }
    seen
}

const DONE: &[u8] = b"\x1b]7501;state=done:app=codex\x07";

/// A working Codex writes `last` and exits `delay` ms later. Gives what was
/// published from there on.
async fn codex_exits(last: &[u8], mark: bool, delay: u64) -> Vec<Published> {
    let world = World::new();
    let pane = world.attach(1);
    wait(3000).await;
    starts(&world, &pane, 1, "codex", CODEX);
    wait(3000).await;
    pane.output(b"\x1b]7501;state=working:app=codex\x07");
    wait(10).await;
    assert_eq!(world.activity(1), Some(Activity::Working));
    let mut changes = world.hub.subscribe();
    let done: &[u8] = if mark { b"\x1b]133;D;0\x07" } else { b"" };
    pane.output(&[last, done].concat());
    if delay > 0 {
        wait(delay).await;
    }
    world.probe.set(root(1), ForegroundRead::NoForeground);
    world.probe.exit(identity(CODEX));
    wait(3000).await;
    endings(&mut changes)
}

#[tokio::test(start_paused = true)]
async fn a_done_just_before_the_exit_is_published_before_the_removal() {
    for mark in [false, true] {
        for delay in [0, 2000] {
            assert_eq!(
                codex_exits(DONE, mark, delay).await,
                [
                    Published::Row(Some(TurnResult::Completed)),
                    Published::Removed
                ],
                "mark: {mark}, delay: {delay}"
            );
        }
    }
}

#[tokio::test(start_paused = true)]
async fn an_exit_with_no_done_gives_no_result() {
    for mark in [false, true] {
        for delay in [0, 2000] {
            assert_eq!(
                codex_exits(b"bye", mark, delay).await,
                [Published::Removed],
                "mark: {mark}, delay: {delay}"
            );
        }
    }
}

/// A confirmed Codex says `done` and its terminal closes, in one burst or a
/// while later: the result is published once, before the run goes (#1181
/// rules 6 and 8).
#[tokio::test(start_paused = true)]
async fn a_done_just_before_the_stream_ends_is_published_before_the_removal() {
    for mark in [false, true] {
        for delay in [0, 100] {
            let world = World::new();
            let pane = world.attach(1);
            wait(3000).await;
            starts(&world, &pane, 1, "codex", CODEX);
            wait(3000).await;
            pane.output(b"\x1b]7501;state=working:app=codex\x07");
            wait(10).await;
            assert_eq!(world.activity(1), Some(Activity::Working));
            let mut changes = world.hub.subscribe();
            let done: &[u8] = if mark { b"\x1b]133;D;0\x07" } else { b"" };
            pane.output(&[DONE, done].concat());
            if delay > 0 {
                wait(delay).await;
            }
            world.end(1);
            wait(3000).await;
            assert_eq!(
                endings(&mut changes),
                [
                    Published::Row(Some(TurnResult::Completed)),
                    Published::Removed
                ],
                "mark: {mark}, delay: {delay}"
            );
        }
    }
}

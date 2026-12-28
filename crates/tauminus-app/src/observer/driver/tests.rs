// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The task, driven through the feed as the session path drives it, on a
//! paused clock, against the fake probe.

use std::sync::Arc;
use std::time::Duration;

use tauminus_domain::{HostRef, SessionId, SessionKind, SessionMeta};

use tauminus_domain::agent_status::Activity;

use super::Driver;
use crate::observer::fake::{FakeProbe, identity};
use crate::observer::feed::{Feed, PaneFeed};
use crate::observer::{ObservationHub, Observations, ObserverMode};
use crate::ports::{
    Candidate, CliId, ForegroundProbe, ForegroundRead, ObserverCapability, ProbeRoot, ReadFailure,
    Repaint, Unavailable,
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
        let hub = Arc::new(ObservationHub::new(ObserverMode::Passive));
        let probe = Arc::new(FakeProbe::new(ObserverCapability::Supported));
        hub.register_backend(HostRef::Local, probe.capability());
        let (feed, queues) = Feed::with_capacity(Arc::clone(&hub), capacity);
        let driver = Driver::new(
            Arc::clone(&hub),
            Arc::clone(&probe) as Arc<dyn ForegroundProbe>,
            queues,
        );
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
    // Before the run is found: not the run's, even once the reads that
    // find it are applied ahead of it.
    pane.output(b"\x1b]7501;state=working:app=codex\x1b\\");
    wait(3000).await;
    assert_eq!(world.shown(1).as_deref(), Some("codex"));
    assert_eq!(world.activity(1), Some(Activity::Unknown));
    // Another product's report changes nothing; a child's never leaves
    // the feed.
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

/// A report is the bound run's only from when it was found: one seen
/// before then is not, even once the read that found it was applied.
#[test]
fn a_report_from_before_the_run_was_found_is_not_its() {
    use super::report_target;
    use crate::ports::{ProcessIdentity, RunGeneration};

    let process = ProcessIdentity::new(10, 1);
    let generation = RunGeneration::new(1);
    let bound = Some((generation, process, 3400));
    assert_eq!(report_target(None, 5000), None);
    assert_eq!(report_target(bound, 3399), None);
    assert_eq!(report_target(bound, 3400), Some((generation, process)));
    assert_eq!(report_target(bound, 9000), Some((generation, process)));
}

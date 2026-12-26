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
    Candidate, CliId, ForegroundProbe, ForegroundRead, ObserverCapability, ProbeRoot, Repaint,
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
        // A keystroke line in the CLI, which alone proves nothing.
        pane.submitted_lines(1);
        wait(3000).await;
        world.shown(1)
    }
    // Nothing lost: the fresh edge binds.
    assert_eq!(run(64).await.as_deref(), Some("claude-code"));
    // Lost: the resync before the next item carries the modes on now, a
    // trusted interactive state, and with the verified identity it binds.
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

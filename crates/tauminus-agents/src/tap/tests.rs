// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tauminus_app::pane_status::PaneStatus;
use tauminus_app::ports::ScreenCheckpoint;
use tauminus_domain::HostId;
use tauminus_domain::agent_status::{
    Activity, AgentState, Evidence, HostTime, ScreenReport, TurnResult,
};
use tauminus_domain::notify_gate::Notice;
use tauminus_domain::osc_status::StatusState;

use super::*;
use crate::pane::SILENCE_AFTER;

struct Backlogged(AgentScreens);

impl ScreenModel for Backlogged {
    fn screen_hash(&self, size: TerminalSize, contents: &[u8]) -> Option<u64> {
        self.0.screen_hash(size, contents)
    }

    fn watch(
        &self,
        host: &HostRef,
        agent: &str,
        size: TerminalSize,
        signals: mpsc::Sender<PaneSignal>,
        status: Arc<PaneStatus>,
    ) -> Arc<dyn OutputTap> {
        for _ in 0..signals.max_capacity() {
            signals.try_send(PaneSignal::Restore(false)).unwrap();
        }
        self.0.watch(host, agent, size, signals, status)
    }

    fn read(
        &self,
        host: &HostRef,
        agent: &str,
        from: ScreenCheckpoint,
        signals: mpsc::Sender<PaneSignal>,
    ) -> Arc<dyn OutputTap> {
        self.0.read(host, agent, from, signals)
    }
}

#[tokio::test(start_paused = true)]
async fn the_pump_hears_the_last_report_before_the_exit() {
    use StatusState::{Idle, Working};
    use TurnResult::{Completed, Failed, Interrupted};

    let screens = Backlogged(AgentScreens::new(RuleBook::built_in(), Handle::current()));
    let cases = [
        (Working, "error", 0, false, Some((Failed, Notice::Failed))),
        (
            Idle,
            "working",
            1,
            false,
            Some((Interrupted, Notice::Failed)),
        ),
        (
            Working,
            "done",
            7,
            false,
            Some((Completed, Notice::Completed)),
        ),
        (Working, "error", 1, true, None),
    ];
    let models: [&dyn ScreenModel; 2] = [&screens.0, &screens];
    for (first, last, code, stop, expected) in cases {
        for model in models {
            for exit_first in [false, true] {
                let run = final_report(model, first, last, code, stop, exit_first);
                let told = tokio::time::timeout(Duration::from_secs(5), run)
                    .await
                    .unwrap();
                assert_eq!(
                    told,
                    Vec::from_iter(expected),
                    "{last}, exit first {exit_first}"
                );
            }
        }
    }
}

async fn final_report(
    model: &dyn ScreenModel,
    first: StatusState,
    last: &str,
    code: u32,
    stop: bool,
    exit_first: bool,
) -> Vec<(TurnResult, Notice)> {
    use tauminus_app::agents::{AgentChange, AgentSessions, ListEvent, StartRequest};
    use tauminus_app::ports::{OutputSink, SinkClosed, TerminalEvent, TerminalStream, Terminator};
    use tauminus_app::{SessionConfig, SessionManager};
    use tauminus_domain::SessionMeta;
    use tauminus_domain::agent_launch::{AgentCli, AgentMode, LaunchToken};
    use tauminus_domain::agent_status::Stamp;

    struct Quiet;
    impl Terminator for Quiet {
        fn terminate(&self) {}
    }
    impl OutputSink for Quiet {
        fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _: Option<u32>) {}
    }

    let manager = Arc::new(SessionManager::new(SessionConfig::default()));
    let agents = Arc::new(AgentSessions::new(Arc::clone(&manager), now));
    let token = LaunchToken::from_bytes([1; 16]);
    let key = agents.reserve_plain(&HostRef::Local, &token);
    let request = StartRequest {
        host: HostRef::Local,
        cli: AgentCli::Codex,
        mode: AgentMode::Normal,
        args: vec![],
        project: None,
        folder: None,
        executable: None,
    };
    let key = agents
        .record_plain(request, key, token, None, None)
        .unwrap();
    let (sink, handle) = agents.sink(Quiet);
    let (tx, events) = mpsc::channel(2);
    let (input, _rx) = mpsc::channel(1);
    let stream = TerminalStream {
        input,
        events,
        terminator: Box::new(Quiet),
    };
    let meta = SessionMeta {
        agent: true,
        ..SessionMeta::local()
    };
    let id = manager.attach(manager.reserve().unwrap(), stream, sink, meta);
    handle.set(id).unwrap();
    agents
        .stream_started(&key, id, &handle, model, size())
        .unwrap();
    let signal = PaneSignal::Evidence {
        evidence: Evidence::Osc7501(Stamp { seq: 1, at: now() }, first),
        rule: None,
    };
    agents.pane(id, &signal).unwrap();
    let mut changes = agents.subscribe();
    if stop {
        manager.close(id).unwrap();
    }
    let bytes = format!("\x1b]7501;state={last}:app=codex\x07");
    let output = TerminalEvent::Output(bytes.into_bytes());
    let exit = TerminalEvent::Exited {
        code: Some(code),
        signal: None,
    };
    let mut batch = [output, exit];
    if exit_first {
        batch.reverse();
    }
    for event in batch {
        tx.try_send(event).unwrap();
    }
    let mut told = Vec::new();
    loop {
        match changes.next().await.unwrap() {
            ListEvent::Change(AgentChange::Removed(removed)) => {
                assert_eq!(removed, key);
                return told;
            }
            ListEvent::Change(AgentChange::Row(row, Some(kind))) => {
                told.push((row.state.result().unwrap(), kind));
            }
            _ => {}
        }
    }
}

const SET: &str = r#"
id = "demo"
version = "1"

[[rules]]
id = "ask"
state = "blocked"
kind = "permission"
priority = 30
line_regex = ['^Allow\?$']

[[rules]]
id = "busy"
state = "working"
priority = 20
contains = ["esc to interrupt"]

[[rules]]
id = "ready"
state = "idle"
priority = 10
line_regex = ['^>']
"#;

#[tokio::test(start_paused = true)]
async fn refusal_after_a_live_resize_clears_permission_on_claude_code_2_1_345() {
    let stream = include_bytes!("../../tests/fixtures/claude-code/resized-worktree-2.1.345.bin");
    assert_resized_worktree_refusal(stream, "v2.1.345").await;
}

#[tokio::test(start_paused = true)]
async fn refusal_after_a_live_resize_clears_permission_on_claude_code_2_1_346() {
    let stream = include_bytes!("../../tests/fixtures/claude-code/resized-worktree-2.1.346.bin");
    assert_resized_worktree_refusal(stream, "v2.1.346").await;
}

/// Both independent Windows `ConPTY` captures have the same redraw boundaries.
/// No declines the linked repository's permissions and returns to the composer.
async fn assert_resized_worktree_refusal(stream: &[u8], version: &str) {
    use crate::screen::Screen;
    use tauminus_domain::agent_status::InputKind;

    // The 14-column welcome banner prints its version across three rows.
    let mut banner = Screen::new(TerminalSize::new(14, 3).unwrap());
    banner.feed(&stream[8275..8345]);
    assert_eq!(
        banner.text().split_whitespace().collect::<String>(),
        version
    );
    let screens = AgentScreens::new(RuleBook::built_in(), Handle::current());
    let (signals, mut receiver) = mpsc::channel(64);
    let mut size = TerminalSize::new(100, 36).unwrap();
    let tap = session(&screens, &HostRef::Local, "claude-code", size, signals);
    let mut state = AgentState::launched(HostTime(0));
    let mut from = 0;
    for (cols, rows, to, kind) in [
        (100, 36, 2035, Some(InputKind::Permission)),
        (48, 32, 4124, Some(InputKind::Permission)),
        (28, 24, 5809, Some(InputKind::Permission)),
        (14, 24, 7872, Some(InputKind::Permission)),
        (14, 24, stream.len(), None),
    ] {
        let next = TerminalSize::new(cols, rows).unwrap();
        if size != next {
            tap.resize(next);
            size = next;
        }
        tap.output(&stream[from..to]);
        from = to;
        settle().await;
        while let Ok(signal) = receiver.try_recv() {
            match signal {
                PaneSignal::Evidence { evidence, .. }
                | PaneSignal::Question { evidence, .. }
                | PaneSignal::AnotherQuestion { evidence, .. } => {
                    state = state.apply(evidence);
                }
                PaneSignal::StillWorking(evidence) => state = state.apply(evidence),
                PaneSignal::Restore(_) => {}
                PaneSignal::Gap | PaneSignal::ReportsLost | PaneSignal::Redrawn => {
                    panic!("lost the recorded redraw at {cols} x {rows}")
                }
            }
        }
        let activity = if kind.is_some() {
            Activity::NeedsInput
        } else {
            Activity::Idle
        };
        assert_eq!(state.activity(), activity, "byte {to} at {cols} x {rows}");
        assert_eq!(state.input_kind(), kind);
    }
}

/// A pane's tap behind its session's scanner, as the pump drives them.
struct Session {
    status: Arc<PaneStatus>,
    tap: Arc<dyn OutputTap>,
    ended: AtomicBool,
}

impl OutputTap for Session {
    fn output(&self, bytes: &[u8]) {
        if !self.ended.load(Ordering::Relaxed) {
            self.status.output(bytes);
            self.tap.output(bytes);
        }
    }

    fn resize(&self, size: TerminalSize) {
        self.tap.resize(size);
    }

    fn repaint(&self, paint: &Repaint) {
        self.tap.repaint(paint);
    }

    fn missed(&self) {
        self.tap.missed();
    }

    fn repainted(&self) {
        self.tap.repainted();
    }

    fn end(&self) {
        self.ended.store(true, Ordering::Relaxed);
        self.tap.end();
    }
}

fn session(
    screens: &AgentScreens,
    host: &HostRef,
    agent: &str,
    size: TerminalSize,
    signals: mpsc::Sender<PaneSignal>,
) -> Arc<dyn OutputTap> {
    let status = Arc::<PaneStatus>::default();
    let tap = screens.watch(host, agent, size, signals, Arc::clone(&status));
    Arc::new(Session {
        status,
        tap,
        ended: AtomicBool::new(false),
    })
}

/// No signal arrived.
const NOTHING: [&str; 0] = [];

fn size() -> TerminalSize {
    TerminalSize::new(40, 10).unwrap()
}

fn host(id: &str) -> HostRef {
    HostRef::Saved(HostId::parse(id).unwrap())
}

fn screens() -> AgentScreens {
    let mut book = RuleBook::default();
    book.update(SET).unwrap();
    AgentScreens::new(book, Handle::current())
}

fn watch(
    screens: &AgentScreens,
    host: &HostRef,
    agent: &str,
) -> (Arc<dyn OutputTap>, mpsc::Receiver<PaneSignal>) {
    let (signals, receiver) = mpsc::channel(64);
    (session(screens, host, agent, size(), signals), receiver)
}

/// Lets the worker run to idle, timers included.
async fn settle() {
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// What arrived so far: screen rules by name, other evidence by kind.
fn drain(receiver: &mut mpsc::Receiver<PaneSignal>) -> Vec<String> {
    let mut seen = Vec::new();
    while let Ok(signal) = receiver.try_recv() {
        seen.push(match signal {
            PaneSignal::Gap => "gap".to_owned(),
            PaneSignal::ReportsLost => "lost".to_owned(),
            PaneSignal::Redrawn => "redrawn".to_owned(),
            PaneSignal::StillWorking(_) => "still working".to_owned(),
            PaneSignal::AnotherQuestion { rule, .. } => format!("{}:another", rule.rule),
            PaneSignal::Restore(on) => format!("restore {on}"),
            PaneSignal::Evidence {
                evidence: Evidence::Screen(_, report),
                rule: Some(rule),
            } => format!("{}:{report:?}", rule.rule),
            PaneSignal::Evidence {
                evidence: Evidence::Osc7501(_, state),
                ..
            } => format!("osc:{state:?}"),
            PaneSignal::Evidence {
                evidence: Evidence::Weak(_),
                ..
            } => "weak".to_owned(),
            PaneSignal::Question { .. } => "question".to_owned(),
            PaneSignal::Evidence {
                evidence: Evidence::Screen(_, ScreenReport::Withdrawn),
                rule: None,
            } => "withdrawn".to_owned(),
            other @ PaneSignal::Evidence { .. } => panic!("{other:?}"),
        });
    }
    seen
}

#[tokio::test(start_paused = true)]
async fn output_through_the_tap_yields_screen_and_osc_evidence() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"\x1b]7501;app=demo:state=working\x07> esc to interrupt");
    settle().await;
    assert_eq!(drain(&mut receiver), ["osc:Working", "busy:Working"]);
    tap.output(b"\r\x1b[K> ");
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
}

#[tokio::test(start_paused = true)]
async fn evaluation_runs_at_most_every_100_ms_per_pane() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    // The screen changes outcome every 30 ms for three seconds:
    // unthrottled, that is 100 outcomes; at 100 ms at most 31.
    for step in 0..100 {
        let frame: &[u8] = if step % 2 == 0 {
            b"\r\x1b[K> esc to interrupt"
        } else {
            b"\r\x1b[KAllow?"
        };
        tap.output(frame);
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    settle().await;
    let seen = drain(&mut receiver);
    assert!((10..=31).contains(&seen.len()), "{} {seen:?}", seen.len());
}

#[tokio::test(start_paused = true)]
async fn a_flood_of_output_does_not_starve_the_rules() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"> esc to interrupt");
    // The worker always has output waiting; evaluation still runs.
    for _ in 0..50 {
        tap.output(b"\r> esc to interrupt");
        tokio::task::yield_now().await;
    }
    settle().await;
    assert_eq!(drain(&mut receiver), ["busy:Working"]);
}

#[tokio::test(start_paused = true)]
async fn output_past_the_queue_is_dropped_and_reported_as_a_gap() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"> ");
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
    // The worker cannot run inside this loop: the fifth chunk is past the
    // queue's bytes and is dropped.
    let chunk = vec![b'x'; 64 * 1024];
    for _ in 0..5 {
        tap.output(&chunk);
    }
    // The worker reads the queue, then hears of the loss.
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
    // Output that redraws part of the screen only: the rules stay quiet.
    tap.output(b"\x1b[3;1H> esc to interrupt");
    settle().await;
    assert_eq!(drain(&mut receiver), NOTHING);
    // A full redraw ends the silence.
    tap.output(REDRAW);
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
}

#[tokio::test(start_paused = true)]
async fn more_messages_than_the_queue_holds_is_a_gap_too() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    for _ in 0..=QUEUE_MESSAGES {
        tap.output(b"x");
    }
    // Still full: dropped too, the same loss.
    tap.output(b"y");
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
    // One gap per loss.
    tap.output(b"z");
    settle().await;
    assert_eq!(drain(&mut receiver), NOTHING);
}

#[tokio::test(start_paused = true)]
async fn a_dropped_last_output_is_a_gap_with_nothing_after_it() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"> esc to interrupt");
    settle().await;
    assert_eq!(drain(&mut receiver), ["busy:Working"]);
    // A full queue before the worker runs, then the turn ends: the idle
    // prompt is dropped and nothing more comes.
    for _ in 0..QUEUE_MESSAGES {
        tap.output(b"\r> esc to interrupt");
    }
    tap.output(b"\r\x1b[K> ");
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
}

#[tokio::test(start_paused = true)]
async fn a_resize_while_output_is_lost_reaches_the_gap() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    for _ in 0..=QUEUE_MESSAGES {
        tap.output(b"x");
    }
    let wide = TerminalSize::new(120, 30).unwrap();
    // Dropped, but remembered for the gap.
    tap.resize(wide);
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
    tap.output(b"\x1b[!p\x1b[2J\x1b[H");
    // 80 columns of text: at the old 40 the prompt would start a row.
    tap.output(&[b'a'; 80]);
    tap.output(b"> ");
    settle().await;
    // The redraw is read at the new size and shows no prompt.
    assert_eq!(drain(&mut receiver), ["redrawn"]);
    tap.output(b"\r\n> ");
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
}

#[tokio::test(start_paused = true)]
async fn a_gap_queued_by_the_tap_is_sent_once_and_in_order() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    // Past the bytes, with message slots left: the resize carries the gap
    // ahead of itself.
    let chunk = vec![b'x'; 64 * 1024];
    for _ in 0..5 {
        tap.output(&chunk);
    }
    tap.resize(TerminalSize::new(120, 30).unwrap());
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
    // The resize after the gap reached the new screen: at 40 columns the
    // prompt would start a row.
    tap.output(b"\x1b[2J\x1b[H");
    tap.output(&[b'a'; 80]);
    tap.output(b"> ");
    settle().await;
    assert_eq!(drain(&mut receiver), NOTHING);
}

/// A full redraw a screen that lost output can trust: DECSTR sets the
/// modes, ED 2 clears, CUP sets the cursor, then the prompt.
const REDRAW: &[u8] = b"\x1b[!p\x1b[2J\x1b[H> ";

/// More than the queue's bytes in one chunk: always dropped.
fn too_big() -> Vec<u8> {
    vec![b'x'; QUEUE_BYTES + 1]
}

#[tokio::test(start_paused = true)]
async fn a_loss_after_queued_output_comes_after_that_output() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    // Queued before the loss: its clear is read before the gap, so the
    // rules stay quiet after it.
    tap.output(REDRAW);
    tap.output(&too_big());
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
    tap.output(b"\r\n> ");
    settle().await;
    assert_eq!(drain(&mut receiver), NOTHING);
}

#[tokio::test(start_paused = true)]
async fn a_loss_before_queued_output_comes_before_that_output() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    tap.output(&too_big());
    // Queued after the loss: it carries the gap, and its clear counts.
    tap.output(REDRAW);
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap", "ready:Idle"]);
}

#[tokio::test(start_paused = true)]
async fn a_gap_needs_no_slot_of_its_own() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    for _ in 1..QUEUE_MESSAGES {
        tap.output(b"x");
    }
    tap.output(&too_big());
    // The last slot: the output and its gap both fit in it.
    tap.output(REDRAW);
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap", "ready:Idle"]);
}

#[tokio::test(start_paused = true)]
async fn a_loss_at_the_end_of_a_pane_still_sends_its_gap() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"> ");
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
    // Lost, then the pane ends before the worker wakes.
    tap.output(&too_big());
    tap.end();
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
}

#[tokio::test(start_paused = true)]
async fn output_the_tap_drops_is_never_copied() {
    let screens = screens();
    let (signals, _receiver) = mpsc::channel(64);
    let tap = screens.open(&HostRef::Local, "demo", size(), signals, Arc::default());
    // Past the bytes.
    let chunk = vec![b'x'; 64 * 1024];
    for _ in 0..4 {
        tap.offer(chunk.len(), || Message::Output(chunk.clone()));
    }
    tap.offer(chunk.len(), || panic!("copied past the bytes"));
    // A gap is owed and the slots run out: the next output is dropped too.
    for _ in 4..QUEUE_MESSAGES {
        tap.offer(0, || Message::Resize(size()));
    }
    tap.offer(0, || panic!("copied with no slot"));
    // Past the slots, with no loss owed.
    let screens = self::screens();
    let (signals, _receiver) = mpsc::channel(64);
    let tap = screens.open(&HostRef::Local, "demo", size(), signals, Arc::default());
    for _ in 0..QUEUE_MESSAGES {
        tap.offer(1, || Message::Output(vec![b'x']));
    }
    tap.offer(1, || panic!("copied with no slot"));
    assert!(lock(&tap.shared.inlet).lost);
}

#[tokio::test(start_paused = true)]
async fn the_tap_never_waits_on_a_stalled_consumer() {
    let screens = screens();
    // Nobody reads the signals; one fits.
    let (signals, _receiver) = mpsc::channel(1);
    let tap = session(&screens, &HostRef::Local, "demo", size(), signals);
    let started = std::time::Instant::now();
    for n in 0..10_000 {
        tap.output(format!("\x1b]7501;app=demo:state=working\x07line {n}\r\n").as_bytes());
    }
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[tokio::test(start_paused = true)]
async fn ending_the_tap_drains_the_queue_and_stops_the_worker() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"\x1b]7501;app=demo:state=idle\x07");
    tap.end();
    // Nothing more goes in.
    tap.output(b"\x1b]7501;app=demo:state=working\x07");
    settle().await;
    assert_eq!(receiver.recv().await.map(|_| ()), Some(()));
    // The worker ended and dropped its sender.
    assert!(receiver.recv().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn dropping_the_last_tap_drains_the_queue_and_stops_the_worker() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"\x1b]7501;app=demo:state=idle\x07");
    // As when set_tap fails on a session that ended: no end() call.
    drop(tap);
    let seen = tokio::time::timeout(Duration::from_secs(5), receiver.recv()).await;
    assert!(matches!(seen, Ok(Some(_))), "queued output was lost");
    // The worker ended and dropped its sender.
    let closed = tokio::time::timeout(Duration::from_secs(5), receiver.recv()).await;
    assert!(matches!(closed, Ok(None)), "the worker still runs");
}

#[tokio::test(start_paused = true)]
async fn a_tap_still_held_keeps_the_worker() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    let held = Arc::clone(&tap);
    drop(tap);
    held.output(b"\x1b]7501;app=demo:state=idle\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["osc:Idle"]);
}

#[tokio::test(start_paused = true)]
async fn a_pane_closed_mid_evaluation_stops_the_worker() {
    let screens = screens();
    let (signals, receiver) = mpsc::channel(64);
    let tap = screens.open(&HostRef::Local, "demo", size(), signals, Arc::default());
    tap.output(b"> esc to interrupt");
    // The receiver goes before the evaluation runs.
    drop(receiver);
    settle().await;
    // The worker is gone: its end of the queue is closed.
    assert!(lock(&tap.shared.inlet).queue.as_ref().unwrap().is_closed());
    // The tap still never waits or fails.
    tap.output(b"more");
}

#[tokio::test(start_paused = true)]
async fn a_rule_update_reaches_live_panes_without_new_output() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"$ waiting");
    settle().await;
    assert_eq!(drain(&mut receiver), NOTHING);
    let newer = SET
        .replace("version = \"1\"", "version = \"2\"")
        .replace("'^>'", "'^\\$'");
    screens.update_rules(&newer).unwrap();
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
}

#[tokio::test(start_paused = true)]
async fn an_invalid_update_changes_nothing_for_live_panes() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"> ");
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
    let broken = SET
        .replace("version = \"1\"", "version = \"2\"")
        .replace("'^>'", "'(>'");
    assert!(screens.update_rules(&broken).is_err());
    settle().await;
    assert_eq!(drain(&mut receiver), NOTHING);
    assert_eq!(
        screens
            .rules_for(&HostRef::Local, "demo")
            .unwrap()
            .0
            .version(),
        "1"
    );
}

/// Runs `change` on another thread while this one holds the book's read
/// lock. True when it finished: it parsed without the write lock.
fn finishes_while_the_book_is_read(screens: &Arc<AgentScreens>, change: fn(&AgentScreens)) -> bool {
    let _reading = read(&screens.book);
    let (done, finished) = std::sync::mpsc::channel();
    let screens = Arc::clone(screens);
    std::thread::spawn(move || {
        change(&screens);
        let _ = done.send(());
    });
    finished.recv_timeout(Duration::from_secs(5)).is_ok()
}

#[test]
fn an_invalid_set_is_refused_without_taking_the_write_lock() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let mut book = RuleBook::default();
    book.update(SET).unwrap();
    let screens = Arc::new(AgentScreens::new(book, runtime.handle().clone()));
    assert!(finishes_while_the_book_is_read(&screens, |screens| {
        let broken = SET
            .replace("version = \"1\"", "version = \"2\"")
            .replace("'^>'", "'(>'");
        assert!(screens.update_rules(&broken).is_err());
    }));
    assert!(finishes_while_the_book_is_read(&screens, |screens| {
        let broken = SET.replace("'^>'", "'(>'");
        assert!(
            screens
                .set_override(HostRef::Local, "demo", &broken)
                .is_err()
        );
    }));
}

#[tokio::test(start_paused = true)]
async fn an_override_reaches_only_panes_on_its_host() {
    let screens = screens();
    let (on_a, mut from_a) = watch(&screens, &host("a"), "demo");
    let (on_b, mut from_b) = watch(&screens, &host("b"), "demo");
    for tap in [&on_a, &on_b] {
        tap.output(b"> ");
    }
    settle().await;
    assert_eq!(drain(&mut from_a), ["ready:Idle"]);
    assert_eq!(drain(&mut from_b), ["ready:Idle"]);
    let mine = SET.replace("id = \"ready\"", "id = \"mine\"");
    screens.set_override(host("a"), "demo", &mine).unwrap();
    settle().await;
    assert_eq!(drain(&mut from_a), ["mine:Idle"]);
    assert_eq!(drain(&mut from_b), NOTHING);
    assert!(screens.clear_override(&host("a"), "demo"));
    settle().await;
    assert_eq!(drain(&mut from_a), ["ready:Idle"]);
}

#[tokio::test(start_paused = true)]
async fn an_agent_with_no_rules_still_gets_osc_evidence() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "unknown-agent");
    tap.output(b"> esc to interrupt\x07\x1b]7501;app=unknown-agent:state=blocked\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["osc:Blocked(None)", "weak"]);
}

#[tokio::test(start_paused = true)]
async fn a_resize_through_the_tap_reaches_the_screen() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"> esc to interrupt");
    settle().await;
    assert_eq!(drain(&mut receiver), ["busy:Working"]);
    // Narrower than the hint: it is cut off.
    tap.resize(TerminalSize::new(8, 10).unwrap());
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
}

#[test]
fn report_numbers_start_above_the_wall_clock() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let screens = AgentScreens::new(RuleBook::default(), runtime.handle().clone());
    let micros = u64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_micros(),
    )
    .unwrap();
    let first = screens.sequence.next();
    assert!(first <= micros && first > micros - 60_000_000);
    assert_eq!(screens.sequence.next(), first + 1);
}

/// The pane's records are its agent's: another program's report neither
/// shows nor makes the agent's next report look new.
#[tokio::test(start_paused = true)]
async fn another_programs_report_leaves_the_agents_records_alone() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"\x1b]7501;app=demo:state=working\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["osc:Working"]);
    tap.output(b"\x1b]7501;app=other:state=idle\x07\x1b]7501;app=demo:state=working\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["still working"]);
}

/// The report printed after a prompt reaches the consumer after the prompt
/// was seen, whether they came in two batches or in one.
#[tokio::test(start_paused = true)]
async fn a_report_does_not_pass_the_prompt_printed_before_it() {
    let ask: &[u8] = b"\x1b[2J\x1b[HAllow?";
    let working: &[u8] = b"\x1b]7501;app=demo:state=working\x07";
    for batches in [
        vec![ask.to_vec(), working.to_vec()],
        vec![[ask, working].concat()],
    ] {
        let screens = screens();
        let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
        tap.output(b"> ");
        settle().await;
        assert_eq!(drain(&mut receiver), ["ready:Idle"]);
        for batch in &batches {
            tap.output(batch);
        }
        settle().await;
        assert_eq!(
            drain(&mut receiver),
            ["ask:NeedsInput(Some(Permission))", "osc:Working"],
            "{} batches",
            batches.len()
        );
    }
}

/// A bell counts before or after a report of the same batch, as printed.
#[tokio::test(start_paused = true)]
async fn a_bell_keeps_its_place_among_the_reports() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "unknown-agent");
    tap.output(b"\x1b]7501;app=unknown-agent:state=working\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["osc:Working"]);
    tap.output(b"\x07\x1b]7501;state=clear\x1b\\");
    settle().await;
    assert_eq!(drain(&mut receiver), ["weak", "osc:Clear"]);
    tap.output(b"\x1b]7501;app=unknown-agent:state=working\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["osc:Working"]);
    tap.output(b"\x1b]7501;state=clear\x1b\\\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["osc:Clear", "weak"]);
}

/// Reports whose output was dropped come after the loss, and no flood holds
/// them back.
#[tokio::test(start_paused = true)]
async fn reports_of_dropped_output_still_come() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    let flood = [
        &b"\x1b]7501;app=demo:state=working\x07"[..],
        &vec![b'x'; QUEUE_BYTES],
    ]
    .concat();
    tap.output(&flood);
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap", "osc:Working"]);
}

/// Fills every slot of the queue, so the tap drops what comes next.
fn fill(tap: &Arc<dyn OutputTap>) {
    for _ in 0..QUEUE_MESSAGES {
        tap.output(b" ");
    }
}

/// Reports of output the full queue dropped, one batch each, lose what one
/// batch would: past eight changes only a gap and the latest come.
#[tokio::test(start_paused = true)]
async fn reports_the_full_queue_holds_back_keep_the_bound_of_one_batch() {
    let states = ["working", "idle"];
    for (count, lost) in [(8, false), (9, true), (40, true)] {
        let screens = screens();
        let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
        settle().await;
        fill(&tap);
        for n in 0..count {
            let report = format!("\x1b]7501;app=demo:state={}\x07", states[n % 2]);
            tap.output(report.as_bytes());
        }
        settle().await;
        let mut expected = vec!["gap".to_owned()];
        let shown = |n: usize| format!("osc:{}", ["Working", "Idle"][n % 2]);
        expected.extend((0..count.min(MAX_CHANGES)).map(shown));
        if lost {
            expected.extend(["lost".to_owned(), shown(count - 1)]);
        }
        assert_eq!(drain(&mut receiver), expected, "{count} reports");
    }
}

/// A `working` said again, or a `clear` after a `clear`, is no change: held
/// back by a full queue, eight of them before a turn's end cost no report, in
/// one chunk or in one chunk each.
#[tokio::test(start_paused = true)]
async fn repeated_reports_do_not_count_against_the_bound() {
    use tauminus_domain::agent_status::{AgentState, HostTime, Source};

    let report = |state: &str| format!("\x1b]7501;app=demo:state={state}\x07");
    let eight = |state| std::iter::repeat_n(state, 8);
    for (ends, result) in [
        (
            eight("working").chain(["done", "idle"]).collect::<Vec<_>>(),
            Some(TurnResult::Completed),
        ),
        (eight("working").chain(["idle", "working"]).collect(), None),
        (
            std::iter::once("working")
                .chain(eight("clear"))
                .chain(["done", "idle"])
                .collect(),
            Some(TurnResult::Completed),
        ),
    ] {
        let reports: Vec<String> = ends.iter().copied().map(report).collect();
        let mut seen = Vec::new();
        for together in [true, false] {
            let screens = screens();
            let (signals, mut receiver) = mpsc::channel(256);
            let tap = session(&screens, &HostRef::Local, "demo", size(), signals);
            settle().await;
            fill(&tap);
            if together {
                tap.output(reports.concat().as_bytes());
            } else {
                for one in &reports {
                    tap.output(one.as_bytes());
                }
            }
            settle().await;
            let mut state = AgentState::launched(HostTime(0));
            let mut names = Vec::new();
            while let Ok(signal) = receiver.try_recv() {
                names.push(
                    format!("{signal:?}")
                        .split(['(', ' ', '{'])
                        .next()
                        .unwrap()
                        .to_owned(),
                );
                state = match signal {
                    PaneSignal::Evidence { evidence, .. }
                    | PaneSignal::Question { evidence, .. }
                    | PaneSignal::AnotherQuestion { evidence, .. }
                    | PaneSignal::StillWorking(evidence) => state.apply(evidence),
                    PaneSignal::Gap => state.mark_gap(Source::Screen),
                    PaneSignal::ReportsLost => state.mark_gap(Source::Osc7501),
                    PaneSignal::Redrawn => state.screen_redrawn(),
                    PaneSignal::Restore(_) => state,
                };
            }
            assert!(
                !names.iter().any(|name| name == "ReportsLost"),
                "{ends:?} {together}: {names:?}"
            );
            if result.is_some() {
                assert_eq!(state.result(), result, "{ends:?} together {together}");
            }
            seen.push((state.activity(), state.result()));
        }
        assert_eq!(seen[0], seen[1], "{ends:?}: one chunk and eight differ");
    }
}

/// Claude Code's permission prompt, lost to a full queue, is not answered by
/// the `working` it reports next: sending stays refused, as when the prompt
/// was seen.
#[tokio::test(start_paused = true)]
async fn a_working_report_does_not_open_sending_over_a_prompt_the_tap_lost() {
    use tauminus_domain::agent_gate::{Refusal, check_user_send};
    use tauminus_domain::agent_status::{Activity, AgentState, HostTime, Source};

    let stream = include_bytes!("../../tests/fixtures/claude-code/resized-worktree-2.1.345.bin");
    let working = b"\x1b]7501;app=claude-code:state=working\x07";
    for full in [false, true] {
        let screens = AgentScreens::new(RuleBook::built_in(), Handle::current());
        let (signals, mut receiver) = mpsc::channel(256);
        let size = TerminalSize::new(100, 36).unwrap();
        let tap = session(&screens, &HostRef::Local, "claude-code", size, signals);
        settle().await;
        if full {
            fill(&tap);
        }
        tap.output(&stream[..2035]);
        settle().await;
        tap.output(working);
        settle().await;
        let mut state = AgentState::launched(HostTime(0));
        while let Ok(signal) = receiver.try_recv() {
            state = match signal {
                PaneSignal::Evidence { evidence, .. }
                | PaneSignal::Question { evidence, .. }
                | PaneSignal::AnotherQuestion { evidence, .. }
                | PaneSignal::StillWorking(evidence) => state.apply(evidence),
                PaneSignal::Gap => state.mark_gap(Source::Screen),
                PaneSignal::ReportsLost => state.mark_gap(Source::Osc7501),
                PaneSignal::Redrawn => state.screen_redrawn(),
                PaneSignal::Restore(_) => state,
            };
        }
        let refusal = if full {
            assert_eq!(state.activity(), Activity::Working);
            Refusal::Stale
        } else {
            assert_eq!(state.activity(), Activity::NeedsInput);
            Refusal::NeedsInput
        };
        assert_eq!(check_user_send(&state), Err(refusal), "full {full}");
    }
}

/// A restored picture of Claude Code's permission prompt is read before the
/// `working` the records took from it, so sending stays refused; a picture
/// that shows nothing new is left out.
#[tokio::test(start_paused = true)]
async fn a_restored_prompt_is_read_before_the_reports_it_came_with() {
    use tauminus_app::ports::Repaint;
    use tauminus_domain::agent_gate::{Refusal, check_user_send};
    use tauminus_domain::agent_status::{Activity, AgentState, Evidence, HostTime, Source};

    let stream = include_bytes!("../../tests/fixtures/claude-code/resized-worktree-2.1.345.bin");
    let working = b"\x1b]7501;app=claude-code:state=working\x07";
    for same in [false, true] {
        let screens = AgentScreens::new(RuleBook::built_in(), Handle::current());
        let (signals, mut receiver) = mpsc::channel(256);
        let size = TerminalSize::new(100, 36).unwrap();
        let status = Arc::<PaneStatus>::default();
        let tap = screens.watch(
            &HostRef::Local,
            "claude-code",
            size,
            signals,
            Arc::clone(&status),
        );
        settle().await;
        tap.repaint(&Repaint::Start { fresh: true });
        tap.repaint(&Repaint::Bytes(stream[..2035].to_vec()));
        // As the session does: the records take the picture's report, then
        // the picture ends and the tap hears of the report.
        status.output(working);
        tap.repaint(&Repaint::End { same });
        tap.reported();
        settle().await;
        let mut state = AgentState::launched(HostTime(0));
        let mut sources = Vec::new();
        while let Ok(signal) = receiver.try_recv() {
            state = match signal {
                PaneSignal::Evidence { evidence, .. }
                | PaneSignal::Question { evidence, .. }
                | PaneSignal::AnotherQuestion { evidence, .. }
                | PaneSignal::StillWorking(evidence) => {
                    sources.push(matches!(evidence, Evidence::Screen(..)));
                    state.apply(evidence)
                }
                PaneSignal::Gap => state.mark_gap(Source::Screen),
                PaneSignal::ReportsLost => state.mark_gap(Source::Osc7501),
                PaneSignal::Redrawn => state.screen_redrawn(),
                PaneSignal::Restore(_) => state,
            };
        }
        if same {
            // The tap had all the picture shows: only the report.
            assert_eq!(sources, [false]);
            continue;
        }
        assert_eq!(sources, [true, false], "the screen first");
        assert_eq!(state.activity(), Activity::NeedsInput);
        assert_eq!(check_user_send(&state), Err(Refusal::NeedsInput));
    }
}

/// A restored picture past the queue that shows something new is lost at
/// its end, before any more output: sending is refused at once. One that
/// shows what the pane has is nothing, and no gap follows it.
#[tokio::test(start_paused = true)]
async fn a_picture_past_the_queue_is_decided_at_its_end() {
    use tauminus_app::ports::Repaint;
    use tauminus_domain::agent_gate::{Refusal, check_user_send};
    use tauminus_domain::agent_status::{AgentState, HostTime, Source};

    for same in [false, true] {
        let screens = AgentScreens::new(RuleBook::built_in(), Handle::current());
        let (signals, mut receiver) = mpsc::channel(256);
        let size = TerminalSize::new(100, 36).unwrap();
        let tap = session(&screens, &HostRef::Local, "claude-code", size, signals);
        settle().await;
        tap.output(b"\x1b]7501;app=claude-code:state=working\x07");
        settle().await;
        let mut state = AgentState::launched(HostTime(0));
        let mut apply = |receiver: &mut mpsc::Receiver<PaneSignal>, gaps: &mut usize| {
            while let Ok(signal) = receiver.try_recv() {
                state = match signal {
                    PaneSignal::Evidence { evidence, .. }
                    | PaneSignal::Question { evidence, .. }
                    | PaneSignal::AnotherQuestion { evidence, .. }
                    | PaneSignal::StillWorking(evidence) => state.apply(evidence),
                    PaneSignal::Gap => {
                        *gaps += 1;
                        state.mark_gap(Source::Screen)
                    }
                    PaneSignal::ReportsLost => state.mark_gap(Source::Osc7501),
                    PaneSignal::Redrawn => state.screen_redrawn(),
                    PaneSignal::Restore(_) => state,
                };
            }
            state
        };
        let mut gaps = 0;
        let before = apply(&mut receiver, &mut gaps);
        assert_eq!(check_user_send(&before), Ok(()));
        // A picture of a plain screen, in pieces, past the queue's bytes.
        tap.repaint(&Repaint::Start { fresh: true });
        let piece = vec![b'x'; 64 * 1024];
        for _ in 0..(QUEUE_BYTES / piece.len() + 2) {
            tap.repaint(&Repaint::Bytes(piece.clone()));
        }
        tap.repaint(&Repaint::End { same });
        settle().await;
        let after = apply(&mut receiver, &mut gaps);
        if same {
            assert_eq!(gaps, 0);
            // More output is read as it comes, with no gap before it.
            tap.output(b" ");
            settle().await;
            apply(&mut receiver, &mut gaps);
            assert_eq!(gaps, 0);
        } else {
            assert_eq!(gaps, 1, "the loss is heard before any more output");
            assert_eq!(check_user_send(&after), Err(Refusal::Stale));
        }
    }
}

/// After lost output, the first read of a whole redraw that shows no prompt
/// ends the screen's gap; one that shows a rule's match is its evidence.
#[tokio::test(start_paused = true)]
async fn a_redraw_after_a_loss_is_reported_once() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    fill(&tap);
    tap.output(b"Allow?");
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
    // Not in sync yet: nothing.
    tap.output(b"text");
    settle().await;
    assert_eq!(drain(&mut receiver), NOTHING);
    tap.output(b"\x1bc plain");
    settle().await;
    assert_eq!(drain(&mut receiver), ["redrawn"]);
    tap.output(b" more");
    settle().await;
    assert_eq!(drain(&mut receiver), NOTHING);
    // A redraw that shows a prompt reports it, as before.
    fill(&tap);
    tap.output(b"lost");
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
    tap.output(b"\x1bcAllow?");
    settle().await;
    assert_eq!(drain(&mut receiver), ["ask:NeedsInput(Some(Permission))"]);
}

/// The same `working` again reaches the consumer as said again, not as a
/// change.
#[tokio::test(start_paused = true)]
async fn a_repeated_working_is_passed_on_as_still_working() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"\x1b]7501;app=demo:state=working\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["osc:Working"]);
    tap.output(b"\x1b]7501;app=demo:state=working\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["still working"]);
}

#[tokio::test(start_paused = true)]
async fn idle_arrives_on_a_timer_with_no_more_output() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"> ");
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(drain(&mut receiver), NOTHING);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
}

/// A reader of a CLI typed by hand, from `contents`.
fn reader(
    screens: &AgentScreens,
    contents: Vec<u8>,
) -> (Arc<dyn OutputTap>, mpsc::Receiver<PaneSignal>) {
    let (signals, receiver) = mpsc::channel(64);
    let from = ScreenCheckpoint {
        size: size(),
        restored_text: None,
        contents,
        title: String::new(),
        progress: String::new(),
    };
    let tap = screens.read(&HostRef::Local, "demo", from, signals);
    (tap, receiver)
}

#[tokio::test(start_paused = true)]
async fn a_reader_reads_no_report_of_its_checkpoint_or_after() {
    let screens = screens();
    // More than the queue holds, with a report and a bell in it.
    let mut contents = b"\x1b]7501;app=demo:state=blocked\x07\x07".to_vec();
    contents.extend(vec![b' '; QUEUE_BYTES]);
    contents.extend_from_slice(b"\x1b[H\x1b[2J> ");
    let (tap, mut receiver) = reader(&screens, contents);
    settle().await;
    assert_eq!(drain(&mut receiver), ["ready:Idle"]);
    tap.output(b"\r\x1b[Kesc to interrupt\x1b]7501;app=demo:state=idle\x07\x07");
    settle().await;
    assert_eq!(drain(&mut receiver), ["busy:Working"]);
    // A holder drew the screen anew: the reader has not seen it.
    tap.repainted();
    settle().await;
    assert_eq!(drain(&mut receiver), ["gap"]);
}

#[tokio::test(start_paused = true)]
async fn a_reader_counts_silence_on_a_timer_and_an_agents_pane_does_not() {
    let screens = screens();
    let (_reader, mut heard) = reader(&screens, b"nothing".to_vec());
    let (tap, mut managed) = watch(&screens, &HostRef::Local, "demo");
    tap.output(b"nothing");
    tokio::time::sleep(Duration::from_millis(2900)).await;
    assert_eq!(drain(&mut heard), NOTHING);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(drain(&mut heard), ["no-rule-matched:Idle"]);
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert_eq!(drain(&mut heard), NOTHING);
    assert_eq!(drain(&mut managed), NOTHING);
    // An agent's pane keeps what it read over a repaint.
    tap.repainted();
    settle().await;
    assert_eq!(drain(&mut managed), NOTHING);
}

/// Applies what arrived so far to `state`.
fn apply_all(receiver: &mut mpsc::Receiver<PaneSignal>, mut state: AgentState) -> AgentState {
    while let Ok(signal) = receiver.try_recv() {
        if let PaneSignal::Evidence { evidence, .. } = signal {
            state = state.apply(evidence);
        }
    }
    state
}

#[tokio::test(start_paused = true)]
async fn turning_the_rules_off_shows_unknown_until_they_are_restored() {
    let screens = screens();
    // A reader of a CLI typed by hand, idle by silence and then by a rule.
    for contents in ["nothing", "> "] {
        let (tap, mut receiver) = reader(&screens, contents.into());
        tokio::time::sleep(SILENCE_AFTER * 2).await;
        let mut state = apply_all(&mut receiver, AgentState::discovered(HostTime(0)));
        assert_eq!(state.activity(), Activity::Idle, "{contents}");

        screens.set_override(HostRef::Local, "demo", "").unwrap();
        tap.output(b"\r\x1b[Kesc to interrupt");
        tokio::time::sleep(SILENCE_AFTER * 4).await;
        state = apply_all(&mut receiver, state);
        assert_eq!(state.activity(), Activity::Unknown, "{contents}");

        assert!(screens.clear_override(&HostRef::Local, "demo"));
        settle().await;
        state = apply_all(&mut receiver, state);
        assert_eq!(state.activity(), Activity::Working, "{contents}");
        tap.end();
    }
}

#[tokio::test(start_paused = true)]
async fn a_pane_started_with_its_rules_off_shows_unknown_until_they_are_restored() {
    let screens = screens();
    screens.set_override(HostRef::Local, "demo", "").unwrap();
    let (tap, mut managed) = watch(&screens, &HostRef::Local, "demo");
    let (typed, mut heard) = reader(&screens, b"> esc to interrupt".to_vec());
    tap.output(b"> esc to interrupt");
    tokio::time::sleep(SILENCE_AFTER * 2).await;
    let mut app = apply_all(&mut managed, AgentState::launched(HostTime(0)));
    let mut hand = apply_all(&mut heard, AgentState::discovered(HostTime(0)));
    assert_eq!(app.activity(), Activity::Unknown);
    assert_eq!(hand.activity(), Activity::Unknown);

    assert!(screens.clear_override(&HostRef::Local, "demo"));
    settle().await;
    app = apply_all(&mut managed, app);
    hand = apply_all(&mut heard, hand);
    assert_eq!(app.activity(), Activity::Working);
    assert_eq!(hand.activity(), Activity::Working);
    typed.end();
}

/// The tap hands each change on with where its report stands, so text after a
/// `clear`'s neighbour is read before the `clear`, not after it.
#[tokio::test(start_paused = true)]
async fn screen_text_in_a_batch_stays_where_it_was_printed() {
    let screens = screens();
    let (tap, mut receiver) = watch(&screens, &HostRef::Local, "demo");
    settle().await;
    tap.output(
        b"\x1b]7501;app=demo:state=idle\x07\r\nesc to interrupt\x1b]7501;app=demo:state=clear\x07\x1b]7501;app=demo:state=idle\x07",
    );
    settle().await;
    assert_eq!(
        drain(&mut receiver),
        ["osc:Idle", "busy:Working", "osc:Clear", "osc:Idle"]
    );
}

/// A whole picture that replaces a permission prompt with a screen showing
/// none retires the prompt: the program's `working` then counts for Send
/// text, never for automatic input. A picture that still shows the prompt, a
/// picture the tap could not take whole, and live output that matches no rule
/// open neither gate (#1181 rules 2 and 3).
#[tokio::test(start_paused = true)]
async fn a_whole_picture_without_the_prompt_retires_it() {
    use tauminus_app::ports::Repaint;
    use tauminus_domain::agent_gate::{check, check_user_send};
    use tauminus_domain::agent_status::{Activity, AgentState, HostTime, Source};

    let asked = b"\x1b]7501;app=demo:state=blocked:kind=permission\x07Allow?";
    let reports = b"\x1b]7501;state=clear\x07\x1b]7501;app=demo:state=working\x07";
    let approved = b"\x1b[H\x1b[2JApproved\r\nRunning task".to_vec();
    let still = b"\x1b[H\x1b[2JApproved?\r\nAllow?".to_vec();
    let huge = [&approved[..], &vec![b' '; QUEUE_BYTES][..]].concat();
    for (how, screen, opens) in [
        ("picture", &approved, true),
        ("picture with the prompt", &still, false),
        ("picture too big to take", &huge, false),
        ("live output", &approved, false),
    ] {
        let screens = screens();
        let (signals, mut receiver) = mpsc::channel(64);
        let status = Arc::<PaneStatus>::default();
        let tap = screens.watch(
            &HostRef::Local,
            "demo",
            size(),
            signals,
            Arc::clone(&status),
        );
        settle().await;
        status.output(asked);
        tap.output(asked);
        settle().await;
        if how == "live output" {
            let bytes = [&screen[..], &reports[..]].concat();
            status.output(&bytes);
            tap.output(&bytes);
        } else {
            tap.repaint(&Repaint::Start { fresh: true });
            tap.repaint(&Repaint::Bytes(screen.clone()));
            // As the session does: the records take the picture's reports
            // before its end.
            status.output(reports);
            tap.repaint(&Repaint::End { same: false });
            tap.reported();
        }
        settle().await;
        let mut state = AgentState::launched(HostTime(0));
        while let Ok(signal) = receiver.try_recv() {
            state = match signal {
                PaneSignal::Evidence { evidence, .. }
                | PaneSignal::Question { evidence, .. }
                | PaneSignal::AnotherQuestion { evidence, .. }
                | PaneSignal::StillWorking(evidence) => state.apply(evidence),
                PaneSignal::Gap => state.mark_gap(Source::Screen),
                PaneSignal::ReportsLost => state.mark_gap(Source::Osc7501),
                PaneSignal::Redrawn => state.screen_redrawn(),
                PaneSignal::Restore(_) => state,
            };
        }
        assert!(check(&state).is_err(), "{how}: automatic input");
        if opens {
            assert_eq!(state.activity(), Activity::Working, "{how}");
            assert_eq!(check_user_send(&state), Ok(()), "{how}");
        } else {
            assert!(check_user_send(&state).is_err(), "{how}: {state:?}");
        }
    }
}

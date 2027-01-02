// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::sync::atomic::{AtomicU8, Ordering};

use tauminus_domain::agent_status::{Activity, HookReport, InputKind, ScreenReport, Stamp};
use tauminus_domain::osc_status::StatusState;
use tauminus_domain::{HostId, RuntimeId, RuntimeInstance, SessionKind, SessionMeta};
use tokio::sync::mpsc;

use super::*;
use crate::SessionConfig;
use crate::ports::{OutputSink, SinkClosed, TerminalEvent, TerminalStream, Terminator};

fn host(name: &str) -> HostRef {
    HostRef::Saved(HostId::parse(name).unwrap())
}

fn key_on(host: &HostRef, n: u8) -> SessionKey {
    SessionKey::new(
        host.clone(),
        RuntimeInstance::plain_agent(&token(n)),
        RuntimeId::parse("pty").unwrap(),
    )
}

fn token(n: u8) -> LaunchToken {
    LaunchToken::from_bytes([n; 16])
}

fn project() -> ProjectId {
    ProjectId::parse("web").unwrap()
}

fn request(on: &HostRef) -> StartRequest {
    StartRequest {
        host: on.clone(),
        cli: AgentCli::ClaudeCode,
        mode: AgentMode::Normal,
        args: Vec::new(),
        project: Some(project()),
        folder: Some("/srv/web".into()),
        executable: None,
    }
}

struct World {
    agents: Arc<AgentSessions>,
    sessions: Arc<SessionManager>,
    /// Launch keys count up from 1.
    launches: AtomicU8,
}

fn world() -> World {
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    World {
        agents: Arc::new(AgentSessions::new(Arc::clone(&sessions), || HostTime(7))),
        sessions,
        launches: AtomicU8::new(0),
    }
}

fn row(agents: &AgentSessions, key: &SessionKey) -> AgentRow {
    agents.row(key).unwrap()
}

/// A recorded agent whose stream is not attached yet.
fn start(world: &World, on: &HostRef) -> SessionKey {
    let launch = token(world.launches.fetch_add(1, Ordering::Relaxed) + 1);
    let key = world.agents.reserve_plain(on, &launch);
    world
        .agents
        .record_plain(request(on), key, launch, None, None)
        .unwrap()
}

/// A recorded agent attached to the made-up stream `id`.
fn started(world: &World, on: &HostRef, id: u128) -> SessionKey {
    let key = start(world, on);
    world.agents.attach(&key, SessionId::new(id)).unwrap();
    key
}

/// An agent attached to stream `id` that reported itself idle.
fn idle_agent(world: &World, on: &HostRef, id: u128) -> SessionKey {
    let key = started(world, on, id);
    reports(world, id, 1, StatusState::Idle);
    key
}

fn evidence(world: &World, id: u128, evidence: Evidence) {
    let signal = PaneSignal::Evidence {
        evidence,
        rule: None,
    };
    world.agents.pane(SessionId::new(id), &signal).unwrap();
}

fn stamp(seq: u64) -> Stamp {
    Stamp {
        seq,
        at: HostTime(seq),
    }
}

/// A screen rule matched in stream `id`.
fn shows(world: &World, id: u128, seq: u64, report: ScreenReport) {
    evidence(world, id, Evidence::Screen(stamp(seq), report));
}

/// The program in stream `id` reported its state through OSC 7501.
fn reports(world: &World, id: u128, seq: u64, state: StatusState) {
    evidence(world, id, Evidence::Osc7501(stamp(seq), state));
}

/// Output of stream `id` was dropped before the screen model read it.
fn lost_output(world: &World, id: u128) {
    world
        .agents
        .pane(SessionId::new(id), &PaneSignal::Gap)
        .unwrap();
}

#[test]
fn two_starts_in_one_project_are_two_records_and_a_known_launch_is_refused() {
    let world = world();
    let web = host("web");
    let first = started(&world, &web, 1);
    let second = started(&world, &web, 2);
    assert_ne!(first, second);
    assert_eq!(row(&world.agents, &first).agent, Some(token(1)));
    assert_eq!(row(&world.agents, &second).agent, Some(token(2)));

    // A report of one stream changes its own record only.
    shows(&world, 1, 1, ScreenReport::Working);
    assert_eq!(
        row(&world.agents, &first).state.activity(),
        Activity::Working
    );
    assert_eq!(
        row(&world.agents, &second).state.activity(),
        Activity::Starting
    );

    let again = world
        .agents
        .record_plain(request(&web), first, token(1), None, None);
    assert!(matches!(again, Err(AgentError::Duplicate)));
    assert_eq!(world.agents.rows().len(), 2);
}

#[test]
fn a_row_tracks_the_screen_while_its_stream_is_attached_and_names_what_is_not_read() {
    let world = world();
    let web = host("web");
    let key = started(&world, &web, 7);
    let attached = row(&world.agents, &key).tracking;
    assert!(attached.screens);
    assert_eq!(
        attached.describe(),
        "The agent's terminal is read; hook events and process exits are not read"
    );

    world.agents.stream_lost(SessionId::new(7));
    let detached = row(&world.agents, &key).tracking;
    assert!(!detached.screens);
    assert_eq!(
        detached.describe(),
        "Status is read only while the agent's terminal is open; hook events and process exits are not read"
    );
}

#[test]
fn the_row_carries_the_mode_the_agent_was_started_with() {
    let world = world();
    let web = host("web");
    let key = world.agents.reserve_plain(&web, &token(1));
    let key = world
        .agents
        .record_plain(request(&web), key, token(1), None, Some(AgentMode::Yolo))
        .unwrap();
    assert_eq!(row(&world.agents, &key).launch_mode, Some(AgentMode::Yolo));
}

fn open_gate_stream(world: &World, agent: bool) -> (SessionId, mpsc::Sender<TerminalEvent>) {
    let (id, events, _) = gate_stream_with_input(world, agent);
    (id, events)
}

fn gate_stream_with_input(
    world: &World,
    agent: bool,
) -> (
    SessionId,
    mpsc::Sender<TerminalEvent>,
    mpsc::Receiver<crate::ports::TerminalInput>,
) {
    gate_stream_of(
        world,
        SessionMeta {
            agent,
            ..SessionMeta::of(SessionKind::Ssh)
        },
    )
}

fn gate_stream_of(
    world: &World,
    meta: SessionMeta,
) -> (
    SessionId,
    mpsc::Sender<TerminalEvent>,
    mpsc::Receiver<crate::ports::TerminalInput>,
) {
    struct Nothing;
    impl Terminator for Nothing {
        fn terminate(&self) {}
    }
    gate_stream_ended_by(world, meta, Box::new(Nothing))
}

fn gate_stream_ended_by(
    world: &World,
    meta: SessionMeta,
    terminator: Box<dyn Terminator>,
) -> (
    SessionId,
    mpsc::Sender<TerminalEvent>,
    mpsc::Receiver<crate::ports::TerminalInput>,
) {
    struct Quiet;
    impl OutputSink for Quiet {
        fn send_output(&self, _: u64, _batch: Vec<u8>) -> Result<(), SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _code: Option<u32>) {}
    }
    let (input, drain) = mpsc::channel(8);
    let (keep, events) = mpsc::channel(8);
    let stream = TerminalStream {
        input,
        events,
        terminator,
    };
    let id = world
        .sessions
        .attach(world.sessions.reserve().unwrap(), stream, Quiet, meta);
    (id, keep, drain)
}

#[tokio::test]
async fn project_notes_reach_a_fake_agent_in_one_paste_without_enter() {
    use crate::diff_notes::{DiffNotes, SaveDiffNote};
    use crate::ports::TerminalInput;
    use crate::state::{DiffNoteSideRecord, MemoryStateStore};

    let world = world();
    let web = host("web");
    let (id, _stream, mut receiver) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, id.get());
    let notes = DiffNotes::new(Arc::new(MemoryStateStore::new()));
    let draft = |path: &str, line, body: &str| SaveDiffNote {
        id: None,
        project_id: "project".into(),
        path: path.into(),
        side: DiffNoteSideRecord::New,
        start_line: line,
        end_line: line,
        quoted: "quoted\x1b[201~\r\nsecond\u{009b}line".into(),
        body: body.into(),
    };
    let first = notes
        .save(draft("src/z.rs", 9, "Review this\r\n"))
        .await
        .unwrap();
    let first_text = "src/z.rs:L9\n> quoted[201~\n> secondline\nReview this";
    let second_text = "src/a.rs:L10\n> quoted[201~\n> secondline\nSecond";
    let third_text = "src/a.rs:L2\n> quoted[201~\n> secondline\nThird";
    for phase in 0..3 {
        let expected = match phase {
            0 => first_text.to_owned(),
            1 => {
                let second = notes.save(draft("src/a.rs", 10, "Second")).await.unwrap();
                let third = notes.save(draft("src/a.rs", 2, "Third")).await.unwrap();
                assert_ne!(first.id, second.id);
                assert_ne!(second.id, third.id);
                format!("{third_text}\n\n{second_text}\n\n{first_text}")
            }
            _ => {
                assert!(
                    notes
                        .delete("project".into(), first.id.clone())
                        .await
                        .unwrap()
                );
                format!("{third_text}\n\n{second_text}")
            }
        };
        let text = notes
            .prepare_send("project")
            .await
            .unwrap()
            .unwrap()
            .payload;
        let writing =
            world
                .agents
                .write_user_send(id, format!("\x1b[200~{text}\x1b[201~"), Vec::new());
        tokio::pin!(writing);
        let message = tokio::select! {
            biased;
            result = &mut writing => panic!("returned before handoff: {result:?}"),
            message = receiver.recv() => message.unwrap(),
        };
        let (message, delivery) = message.split_delivery();
        let delivery = delivery.unwrap();
        assert_eq!(
            delivery.poll_start(|| std::task::Poll::Ready(()), |()| true),
            std::task::Poll::Ready(Some(()))
        );
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(writing.as_mut().poll(cx)))
                .await
                .is_pending()
        );
        delivery.finished();
        assert_eq!(
            message,
            TerminalInput::Text(format!("\x1b[200~{expected}\x1b[201~"))
        );
        writing.await.unwrap().unwrap();
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test]
async fn user_send_keeps_diff_notes_when_the_tail_fails() {
    use crate::diff_notes::{DiffNotes, SaveDiffNote};
    use crate::state::{DiffNoteSideRecord, MemoryStateStore};
    use std::task::Poll;

    let world = world();
    let web = host("web");
    let (id, _stream, mut receiver) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, id.get());
    let notes = DiffNotes::new(Arc::new(MemoryStateStore::new()));
    let saved = notes
        .save(SaveDiffNote {
            id: None,
            project_id: "project".into(),
            path: "src/lib.rs".into(),
            side: DiffNoteSideRecord::New,
            start_line: 1,
            end_line: 1,
            quoted: String::new(),
            body: "Review this".into(),
        })
        .await
        .unwrap();
    let prepared = notes.prepare_send("project").await.unwrap().unwrap();
    let send = async {
        let result = world
            .agents
            .write_user_send(id, prepared.payload, Vec::new())
            .await
            .unwrap();
        if result.is_ok() {
            notes.consume_sent("project", prepared.notes).await.unwrap();
        }
        result
    };
    tokio::pin!(send);
    let message = tokio::select! {
        biased;
        result = &mut send => panic!("returned before handoff: {result:?}"),
        message = receiver.recv() => message.unwrap(),
    };
    let (_, delivery) = message.split_delivery();
    let delivery = delivery.unwrap();
    assert_eq!(
        delivery.poll_start(|| Poll::Ready(1), |count| *count > 0),
        Poll::Ready(Some(1))
    );
    assert!(
        std::future::poll_fn(|cx| Poll::Ready(send.as_mut().poll(cx)))
            .await
            .is_pending()
    );

    delivery.failed_tail();
    let refused = send.await.unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::PartialWrite);
    assert_eq!(notes.list("project".into()).await.unwrap(), [saved]);
    assert!(receiver.try_recv().is_err());
}

#[tokio::test]
async fn user_send_refuses_unknown_and_waiting_with_no_ticket_or_queued_bytes() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut receiver) = gate_stream_with_input(&world, true);
    for reason in [Refusal::Unknown, Refusal::NeedsInput] {
        if reason == Refusal::NeedsInput {
            idle_agent(&world, &web, id.get());
            reports(
                &world,
                id.get(),
                2,
                StatusState::Blocked(Some(InputKind::Permission)),
            );
        }
        let gated = world.agents.gate_user_send(id).unwrap_err();
        let write = world
            .agents
            .write_user_send(id, "note".into(), Vec::new())
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(gated.skip.refusal, reason);
        assert_eq!(write, gated);
        assert!(write.confirmation.is_none());
        assert!(receiver.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn context_paste_checks_the_confirmed_session_and_waits_for_the_receiver() {
    use crate::ports::TerminalInput;
    use std::task::Poll;
    let world = world();
    let web = host("web");
    let (id, _stream, mut receiver) = gate_stream_with_input(&world, true);
    let (other, _other_stream, mut other_receiver) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, id.get());
    idle_agent(&world, &web, other.get());
    reports(
        &world,
        id.get(),
        2,
        StatusState::Blocked(Some(InputKind::Permission)),
    );
    let ticket = world
        .agents
        .gate_context_send(id)
        .unwrap_err()
        .confirmation
        .unwrap();
    let rejected = world
        .agents
        .write_confirmed_user_send(other, "file.txt".into(), &ticket, Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(rejected.skip.refusal, Refusal::Changed);
    assert!(other_receiver.try_recv().is_err());

    let (late, ()) = tokio::join!(
        world
            .agents
            .write_confirmed_user_send(id, "file.txt".into(), &ticket, Vec::new()),
        async {
            let (_, delivery) = receiver.recv().await.unwrap().split_delivery();
            tokio::time::advance(HANDOFF + Duration::from_millis(1)).await;
            assert_eq!(
                delivery.unwrap().poll_start::<()>(
                    || panic!("an expired handoff wrote the selected path"),
                    |()| true,
                ),
                Poll::Ready(None),
            );
        },
    );
    assert_eq!(late.unwrap().unwrap_err().skip.refusal, Refusal::Busy);

    let writing =
        world
            .agents
            .write_confirmed_user_send(id, "file.txt".into(), &ticket, Vec::new());
    tokio::pin!(writing);
    let message = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = receiver.recv() => message.unwrap(),
    };
    let (content, delivery) = message.split_delivery();
    assert_eq!(content, TerminalInput::Text("file.txt".into()));
    let delivery = delivery.unwrap();
    assert_eq!(
        delivery.poll_start(|| Poll::Ready(()), |()| true),
        Poll::Ready(Some(()))
    );
    delivery.finished();
    writing.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_user_send_refuses_a_prompt_that_arrives_before_the_writer() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut receiver) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, id.get());
    let writing = world.agents.write_user_send(id, "note".into(), Vec::new());
    tokio::pin!(writing);
    let message = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = receiver.recv() => message.unwrap(),
    };
    reports(
        &world,
        id.get(),
        2,
        StatusState::Blocked(Some(InputKind::Permission)),
    );
    let (_, delivery) = message.split_delivery();
    assert_eq!(
        delivery
            .unwrap()
            .poll_start::<()>(|| panic!("a user send reached the prompt"), |()| true),
        std::task::Poll::Ready(None)
    );
    let refused = writing.await.unwrap().unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::NeedsInput);
    assert!(refused.confirmation.is_none());
}

#[tokio::test]
async fn the_gate_refuses_a_needs_input_target_and_returns_it_in_the_skipped_list() {
    let world = world();
    let web = host("web");
    let (id1, _one) = open_gate_stream(&world, true);
    let (id2, _two) = open_gate_stream(&world, true);
    let idle = idle_agent(&world, &web, id1.get());
    let waiting = idle_agent(&world, &web, id2.get());
    reports(
        &world,
        id2.get(),
        2,
        StatusState::Blocked(Some(InputKind::Permission)),
    );
    // A stream that shows no agent is no business of the gate.
    let (plain, _keep) = open_gate_stream(&world, false);

    let gated = world.agents.gate(&[id1, id2, plain]);

    assert_eq!(gated.allowed, [plain]);
    assert_eq!(
        gated.skipped,
        [
            GateSkip {
                id: id1,
                key: Some(idle.clone()),
                refusal: Refusal::Advisory
            },
            GateSkip {
                id: id2,
                key: Some(waiting),
                refusal: Refusal::NeedsInput,
            }
        ]
    );
    assert_eq!(row(&world.agents, &idle).state.activity(), Activity::Idle);
}

#[tokio::test]
async fn the_gate_refuses_unknown_and_stale_targets_with_distinct_reasons() {
    let world = world();
    let (web, bare) = (host("web"), host("bare"));
    let (id1, _one) = open_gate_stream(&world, true);
    let (id2, _two) = open_gate_stream(&world, true);
    let (id3, _three) = open_gate_stream(&world, true);
    let fresh = idle_agent(&world, &web, id1.get());
    let stale = idle_agent(&world, &web, id2.get());
    lost_output(&world, id2.get());
    let unknown = started(&world, &bare, id3.get());
    reports(&world, id3.get(), 1, StatusState::Working);
    // The program withdrew its status.
    reports(&world, id3.get(), 2, StatusState::Clear);

    let gated = world.agents.gate(&[id1, id2, id3]);

    assert_eq!(gated.allowed, Vec::<SessionId>::new());
    let reasons: Vec<_> = gated
        .skipped
        .iter()
        .map(|skip| (skip.key.clone().unwrap(), skip.refusal))
        .collect();
    assert_eq!(
        reasons,
        [
            (fresh, Refusal::Advisory),
            (stale, Refusal::Stale),
            (unknown, Refusal::Unknown)
        ]
    );
    assert_ne!(Refusal::Stale.reason(), Refusal::Unknown.reason());

    // A lost connection leaves the pane no agent to write to.
    world.agents.stream_lost(id1);
    let gated = world.agents.gate(&[id1]);
    assert_eq!(gated.skipped[0].refusal, Refusal::Unknown);
}

#[tokio::test]
async fn an_agent_pane_with_no_record_is_refused_as_unknown() {
    let world = world();
    let (agent_pane, _keep_agent) = open_gate_stream(&world, true);
    let (plain, _keep_plain) = open_gate_stream(&world, false);

    let gated = world.agents.gate(&[agent_pane, plain]);

    assert_eq!(gated.allowed, [plain]);
    assert_eq!(
        gated.skipped,
        [GateSkip {
            id: agent_pane,
            key: None,
            refusal: Refusal::Unknown,
        }]
    );
}

#[tokio::test]
async fn an_automatic_interrupt_never_waits_for_queue_space() {
    let world = world();
    let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
    world
        .sessions
        .write_text(id, "in flight".into())
        .await
        .unwrap();
    let active = receiver.recv().await.unwrap().at_writer().unwrap();
    assert_eq!(
        world
            .agents
            .write_input(id, "\u{3}".into(), None, Vec::new())
            .await
            .unwrap()
            .unwrap_err()
            .skip
            .refusal,
        Refusal::Busy
    );
    world
        .sessions
        .write_text(id, "queued".into())
        .await
        .unwrap();
    drop(active);
    assert_eq!(
        world
            .agents
            .write_input(id, "\u{3}".into(), None, Vec::new())
            .await
            .unwrap()
            .unwrap_err()
            .skip
            .refusal,
        Refusal::Busy
    );
    drop(receiver.recv().await.unwrap().at_writer().unwrap());
    for _ in 0..receiver.capacity() {
        world
            .sessions
            .write_text(id, "manual".into())
            .await
            .unwrap();
    }
    let skipped = world
        .agents
        .write_input(id, "\u{3}".into(), None, Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(skipped.skip.refusal, Refusal::Busy);
    while let Ok(input) = receiver.try_recv() {
        assert!(
            matches!(input.at_writer().unwrap().0, crate::ports::TerminalInput::Text(s) if s == "manual")
        );
    }
    let (result, input) = tokio::join!(
        world
            .agents
            .write_input(id, "\u{3}".into(), None, Vec::new()),
        async { receiver.recv().await.unwrap().at_writer().unwrap().0 }
    );
    assert_eq!(result.unwrap(), Ok(()));
    assert!(matches!(input, crate::ports::TerminalInput::Text(s) if s == "\u{3}"));
}

#[tokio::test]
async fn a_fresh_same_kind_prompt_after_a_gap_refuses_the_old_confirmation() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut input) = gate_stream_with_input(&world, true);
    started(&world, &web, id.get());
    shows(&world, id.get(), 1, ScreenReport::Idle);
    let prompt = ScreenReport::NeedsInput(Some(InputKind::Permission));
    shows(&world, id.get(), 2, prompt);
    let old = world
        .agents
        .gate_input(id, None)
        .unwrap_err()
        .confirmation
        .unwrap();
    lost_output(&world, id.get());
    shows(&world, id.get(), 4, prompt);
    let refused = world.agents.gate_input(id, Some(&old)).unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::Changed);
    assert_ne!(refused.confirmation.unwrap(), old);
    assert!(input.try_recv().is_err());
}

#[tokio::test]
async fn a_confirmed_answer_refuses_a_new_prompt_at_the_writer() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut input) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, id.get());
    let prompt = StatusState::Blocked(Some(InputKind::Permission));
    reports(&world, id.get(), 2, prompt);
    let offer = offered(&world, id);
    let writing = world
        .agents
        .write_input(id, "old answer".into(), Some(&offer), Vec::new());
    tokio::pin!(writing);
    let answer = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = input.recv() => message.unwrap(),
    };
    let (_, delivery) = answer.split_delivery();
    let delivery = delivery.unwrap();
    // The prompt changes after admission and before the writer's handoff,
    // which decides under the record lock.
    reports(&world, id.get(), 3, StatusState::Working);
    reports(&world, id.get(), 4, prompt);
    assert_eq!(
        delivery.poll_start::<()>(|| panic!("old answer reached the writer"), |()| true),
        std::task::Poll::Ready(None)
    );
    assert_eq!(
        writing.await.unwrap().unwrap_err().skip.refusal,
        Refusal::Changed
    );
    assert!(input.try_recv().is_err());
}

/// A rule that matched `1. Yes` approved a command in a Claude Code the user
/// had typed: that agent has no record, and the gate let everything through.
#[tokio::test]
async fn a_question_of_an_agent_typed_by_hand_takes_no_automatic_input() {
    use crate::observer::fake::{FakeProducer, identity, local, status};
    use tauminus_domain::osc_status::StatusReport;

    let world = world();
    let producer = FakeProducer::new();
    world.agents.guard_observed(Arc::clone(&producer.hub));
    let (id, _keep, mut input) = gate_stream_with_input(&world, false);
    let mut pane = local(1);
    pane.binding.session = id;
    let run = producer.attach_as(pane);
    let refusal = || {
        let refused = world.agents.gate_input(id, None).unwrap_err();
        assert_eq!(refused.confirmation, None);
        refused.skip.refusal
    };
    assert!(world.agents.gate_input(id, None).is_ok(), "a plain shell");
    let badge = |cli| producer.hub.batch(|batch| batch.recognize(id, run, cli));
    badge(Some(crate::ports::CliId::new("claude-code").unwrap())).unwrap();
    assert_eq!(refusal(), Refusal::Unknown, "in front, and no run yet");
    badge(None).unwrap();
    producer
        .hub
        .batch(|batch| batch.report(id, run, identity(9), status("claude-code")))
        .unwrap();
    assert_eq!(refusal(), Refusal::Unknown);
    let says = |seq, state| {
        let report = StatusReport {
            state,
            question: None,
            app: Some("claude-code".into()),
            id: None,
        };
        producer
            .hub
            .batch(|batch| batch.status_report(id, run, identity(9), &report, stamp(seq)))
            .unwrap();
    };
    let asks = StatusState::Blocked(Some(InputKind::Permission));
    says(1, asks);
    assert_eq!(refusal(), Refusal::NeedsInput);
    let refused = world.agents.write_input(id, "1\r".into(), None, vec![]);
    assert_eq!(
        refused.await.unwrap().unwrap_err().skip.refusal,
        Refusal::NeedsInput
    );
    assert!(input.try_recv().is_err());

    // Admitted while it works, it asks before the first byte goes out.
    says(2, StatusState::Working);
    let writing = world.agents.write_input(id, "1\r".into(), None, vec![]);
    tokio::pin!(writing);
    let message = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = input.recv() => message.unwrap(),
    };
    says(3, asks);
    let (_, delivery) = message.split_delivery();
    assert_eq!(
        delivery
            .unwrap()
            .poll_start::<()>(|| panic!("the answer reached the writer"), |()| true),
        std::task::Poll::Ready(None)
    );
    assert_eq!(
        writing.await.unwrap().unwrap_err().skip.refusal,
        Refusal::NeedsInput
    );

    // Behind the shell's prompt a stopped one blocks nothing but its question.
    producer
        .hub
        .batch(|batch| batch.mark_stale(id, run))
        .unwrap();
    assert_eq!(refusal(), Refusal::NeedsInput);
    says(4, StatusState::Clear);
    assert!(
        world.agents.gate_input(id, None).is_ok(),
        "stopped, unknown"
    );
}

/// Claude Code inside a hand-typed `ssh` or `wsl`: no process to read and so
/// no run, but its report is in the pane.
#[tokio::test]
async fn a_question_reported_with_no_run_takes_no_automatic_input() {
    let world = world();
    let (id, keep, _input) = gate_stream_with_input(&world, false);
    for (report, refusal) in [
        ("blocked:permission", Some(Refusal::NeedsInput)),
        ("working", None),
    ] {
        let output = format!("\x1b]7501;state={report}:app=claude-code\x07");
        keep.send(TerminalEvent::Output(output.into()))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while world
                .agents
                .gate_input(id, None)
                .err()
                .map(|refused| refused.skip.refusal)
                != refusal
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{report}"));
    }
}

#[tokio::test]
async fn a_write_its_transport_cannot_take_at_once_is_busy_and_never_sent_later() {
    let world = world();
    let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
    let writing = world
        .agents
        .write_input(id, "make deploy\r".into(), None, Vec::new());
    tokio::pin!(writing);
    let message = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = receiver.recv() => message.unwrap(),
    };
    let (_, delivery) = message.split_delivery();
    let delivery = delivery.unwrap();
    assert_eq!(
        delivery.poll_start(|| std::task::Poll::<()>::Pending, |()| false),
        std::task::Poll::Ready(None)
    );
    assert_eq!(
        writing.await.unwrap().unwrap_err().skip.refusal,
        Refusal::Busy
    );
    // The transport becomes ready: the write was refused and stays so.
    assert_eq!(
        delivery.poll_start::<()>(|| panic!("a busy write reached the writer"), |()| true),
        std::task::Poll::Ready(None)
    );
    assert!(!delivery.begin());
}

/// Waits until the session's kept output ends with `text`.
async fn shown(world: &World, id: SessionId, text: &[u8]) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !world.sessions.tail(id).unwrap().0.ends_with(text) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the output reached the session tail");
}

/// A write admitted while `prompt` comes in on its way to the writer.
async fn write_while_shown(prompt: &'static [u8]) -> (Result<(), Refusal>, bool) {
    let world = world();
    let (id, output, mut receiver) = gate_stream_with_input(&world, false);
    let (result, written) = tokio::join!(
        world
            .agents
            .write_input(id, "ls\r".into(), None, Vec::new()),
        async {
            let message = receiver.recv().await.unwrap();
            output
                .send(TerminalEvent::Output(prompt.to_vec()))
                .await
                .unwrap();
            shown(&world, id, prompt).await;
            // Dropped after the first write when it is let out: reported sent.
            message.at_writer().is_some()
        }
    );
    (
        result.unwrap().map_err(|refused| refused.skip.refusal),
        written,
    )
}

#[tokio::test]
async fn a_secret_prompt_that_arrives_before_the_writer_decides_refuses_the_write() {
    for prompt in [
        &b"$ sudo -v\r\n[sudo] password for ops: "[..],
        b"$ su -\r\nPassword: ",
        b"login: ops\r\nPassword:",
        b"$ mysql -u root -p\r\nEnter password: ",
        b"Enter passphrase for key '/home/ops/.ssh/id_ed25519': ",
    ] {
        assert_eq!(
            write_while_shown(prompt).await,
            (Err(Refusal::SecretPrompt), false),
            "{}",
            String::from_utf8_lossy(prompt)
        );
    }
}

#[tokio::test]
async fn an_active_file_offer_reports_why_an_automatic_interrupt_was_skipped() {
    #[derive(Debug, Default)]
    struct Offers(tokio::sync::Notify);

    impl crate::ports::TransferHost for Offers {
        fn offered(
            &self,
            _: SessionId,
            _: u64,
            _: tauminus_domain::Wants,
            _: crate::ports::TransferKind,
        ) {
            self.0.notify_one();
        }
        fn event(&self, _: SessionId, _: crate::ports::TransferEvent) {}
    }

    let world = world();
    let offers = Arc::new(Offers::default());
    world.sessions.set_transfer_host(offers.clone());
    let (id, output, mut input) = gate_stream_of(
        &world,
        SessionMeta {
            transfers: true,
            ..SessionMeta::of(SessionKind::Ssh)
        },
    );
    output
        .send(TerminalEvent::Output(
            b"rz\r**\x18B00000000000000\r\x8a\x11".to_vec(),
        ))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), offers.0.notified())
        .await
        .unwrap();
    let offer = world.sessions.waiting_offer(id).unwrap().unwrap();
    let refused = world
        .agents
        .write_input(id, "\u{3}".into(), None, vec![])
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::Transferring);
    assert!(input.try_recv().is_err());
    assert_eq!(world.sessions.waiting_offer(id).unwrap(), Some(offer));
}

#[tokio::test]
async fn a_serial_line_under_xon_xoff_takes_no_automatic_input() {
    // The device can send XOFF with nothing queued and show a sign-in
    // prompt before XON: a write taken then would land there.
    let world = world();
    let (paced, _keep, mut input) = gate_stream_of(
        &world,
        SessionMeta {
            software_flow: true,
            ..SessionMeta::of(SessionKind::Serial)
        },
    );
    let (plain, _plain_keep, _plain_input) =
        gate_stream_of(&world, SessionMeta::of(SessionKind::Serial));
    let gated = world.agents.gate(&[paced, plain]);
    assert_eq!(gated.allowed, [plain]);
    assert_eq!(
        gated.skipped.iter().map(|s| s.refusal).collect::<Vec<_>>(),
        [Refusal::SoftwareFlow]
    );
    let refused = world
        .agents
        .write_input(paced, "ls\r".into(), None, Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::SoftwareFlow);
    assert!(input.try_recv().is_err(), "nothing reached the writer");
}

fn guard(session: SessionId, epoch: u64, seen: Option<u64>) -> InputGuard {
    InputGuard {
        session,
        epoch,
        seen,
    }
}

/// A broadcast write to `peer`, decided at the epochs given and at the
/// source output `seen`, whose writer becomes ready after `change` runs.
async fn write_after(
    world: &World,
    peer: SessionId,
    receiver: &mut mpsc::Receiver<crate::ports::TerminalInput>,
    guards: Vec<InputGuard>,
    change: impl AsyncFnOnce(),
) -> (Result<(), Refusal>, bool) {
    let writing = world
        .agents
        .write_input(peer, "eckout ".into(), None, guards);
    tokio::pin!(writing);
    let message = tokio::select! {
        biased;
        result = &mut writing => panic!("returned before handoff: {result:?}"),
        message = receiver.recv() => message.unwrap(),
    };
    change().await;
    let (_, delivery) = message.split_delivery();
    let sent = delivery
        .unwrap()
        .poll_start::<()>(|| std::task::Poll::Ready(()), |()| true)
        == std::task::Poll::Ready(Some(()));
    (
        writing
            .await
            .unwrap()
            .map_err(|refused| refused.skip.refusal),
        sent,
    )
}

#[tokio::test]
async fn a_pane_that_leaves_the_broadcast_before_its_writer_is_ready_takes_nothing() {
    let world = world();
    let (source, _source_output, _source_input) = gate_stream_with_input(&world, false);
    let (peer, _peer_output, mut receiver) = gate_stream_with_input(&world, false);
    world.agents.input_changed(peer, 1);
    world.agents.input_changed(source, 4);
    let guards = vec![guard(peer, 1, None), guard(source, 4, None)];
    // The peer leaves after the view asked and before its writer is ready.
    let left = write_after(&world, peer, &mut receiver, guards.clone(), async || {
        world.agents.input_changed(peer, 2);
    })
    .await;
    assert_eq!(left, (Err(Refusal::Retargeted), false));
    // So does the source's own change.
    let guards = vec![guard(peer, 2, None), guard(source, 4, None)];
    let source_changed = write_after(&world, peer, &mut receiver, guards, async || {
        world.agents.input_changed(source, 5);
    })
    .await;
    assert_eq!(source_changed, (Err(Refusal::Retargeted), false));
    // A late report of an older epoch changes nothing.
    world.agents.input_changed(peer, 1);
    let guards = vec![guard(peer, 2, None), guard(source, 5, None)];
    assert_eq!(
        write_after(&world, peer, &mut receiver, guards, async || {}).await,
        (Ok(()), true)
    );
}

#[tokio::test]
async fn a_write_carries_its_epoch_ahead_of_the_view_report() {
    let world = world();
    let (peer, _keep, mut receiver) = gate_stream_with_input(&world, false);
    // The view changed to epoch 3 and decided there; its report is late.
    assert_eq!(
        write_after(
            &world,
            peer,
            &mut receiver,
            vec![guard(peer, 3, None)],
            async || {}
        )
        .await,
        (Ok(()), true)
    );
    // A write decided before that change now finds it.
    let refused = world
        .agents
        .write_input(peer, "ls\r".into(), None, vec![guard(peer, 2, None)])
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::Retargeted);
    assert!(receiver.try_recv().is_err(), "nothing reached the writer");
}

#[tokio::test]
async fn a_sign_in_prompt_on_the_broadcast_source_refuses_the_peer_write_before_the_view_catches_up()
 {
    let world = world();
    let (source, output, _source_input) = gate_stream_with_input(&world, false);
    let (peer, _peer_output, mut receiver) = gate_stream_with_input(&world, false);
    let result = write_after(
        &world,
        peer,
        &mut receiver,
        vec![guard(peer, 1, None), guard(source, 1, None)],
        async || {
            output
                .send(TerminalEvent::Output(b"Password: ".to_vec()))
                .await
                .unwrap();
            shown(&world, source, b"Password: ").await;
        },
    )
    .await;
    assert_eq!(result, (Err(Refusal::SecretPrompt), false));
}

#[tokio::test]
async fn editing_the_completion_prefix_after_admission_refuses_the_suffix() {
    for on_source in [true, false] {
        let world = world();
        let (source, output, mut source_input) = gate_stream_with_input(&world, false);
        let (peer, _peer_output, mut peer_input) = gate_stream_with_input(&world, false);
        output
            .send(TerminalEvent::Output(b"$ git ch".to_vec()))
            .await
            .unwrap();
        shown(&world, source, b"$ git ch").await;
        let seen = world.sessions.received(source).unwrap();
        let (target, input) = if on_source {
            (source, &mut source_input)
        } else {
            (peer, &mut peer_input)
        };
        let result = write_after(
            &world,
            target,
            input,
            vec![guard(source, 0, Some(seen))],
            async || {
                output
                    .send(TerminalEvent::Output(b"x".to_vec()))
                    .await
                    .unwrap();
                shown(&world, source, b"x").await;
            },
        )
        .await;
        assert_eq!(
            result,
            (Err(Refusal::PromptMoved), false),
            "source write: {on_source}"
        );
    }
}

#[tokio::test]
async fn a_source_prompt_that_moves_on_before_the_writer_is_ready_refuses_the_write() {
    let world = world();
    let (source, output, _source_input) = gate_stream_with_input(&world, false);
    let (peer, _peer_output, mut receiver) = gate_stream_with_input(&world, false);
    output
        .send(TerminalEvent::Output(b"$ git ch".to_vec()))
        .await
        .unwrap();
    shown(&world, source, b"$ git ch").await;
    let seen = world.sessions.received(source).unwrap();
    // The echo of the accepted suffix keeps the prompt.
    let echoed = write_after(
        &world,
        peer,
        &mut receiver,
        vec![guard(source, 0, Some(seen))],
        async || {
            output
                .send(TerminalEvent::Output(b"eckout ".to_vec()))
                .await
                .unwrap();
            shown(&world, source, b"eckout ").await;
        },
    )
    .await;
    assert_eq!(echoed, (Ok(()), true));
    // Cursor visibility and color after the host echoed the suffix leave
    // the accepted line alone.
    assert_eq!(
        write_after(
            &world,
            peer,
            &mut receiver,
            vec![guard(source, 0, Some(seen))],
            async || {
                let cursor = b"\x1b[?25l\x1b[0m\x1b[?25h";
                output
                    .send(TerminalEvent::Output(cursor.to_vec()))
                    .await
                    .unwrap();
                shown(&world, source, cursor).await;
            }
        )
        .await,
        (Ok(()), true)
    );
    // A new prompt after the view asked.
    let moved = write_after(
        &world,
        peer,
        &mut receiver,
        vec![guard(source, 0, Some(seen))],
        async || {
            output
                .send(TerminalEvent::Output(b"\r\n$ ".to_vec()))
                .await
                .unwrap();
            shown(&world, source, b"\r\n$ ").await;
        },
    )
    .await;
    assert_eq!(moved, (Err(Refusal::PromptMoved), false));
}

/// A holder's picture that replaces a pane's screen, as a reconnect paints
/// it. Waits until the session took it.
async fn paint_screen(
    world: &World,
    id: SessionId,
    output: &mpsc::Sender<TerminalEvent>,
    screen: &[u8],
) {
    use crate::ports::Repaint;
    // A record only to see that the picture was taken.
    let mark = b"\x1b]7501;state=clear\x1b\\\x1b]7501;state=idle:app=sh\x1b\\";
    for paint in [
        Repaint::Start { fresh: true },
        Repaint::Bytes([screen, &mark[..]].concat()),
        Repaint::End { same: false },
    ] {
        output.send(TerminalEvent::Repaint(paint)).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while world
            .sessions
            .status(id)
            .unwrap()
            .records()
            .effective()
            .is_none()
        {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the picture reached the session");
}

/// A completion queued at `$ ec`, and the screen that pane shows replaced by
/// a picture of a secret prompt or of a new prompt before the writer takes it:
/// refused as the same text arriving as output is, for a write to the pane
/// itself and to a broadcast peer, at both kinds of writer, and for a secret
/// prompt pictured on the peer (#1181).
#[tokio::test]
async fn a_picture_that_replaces_the_prompt_refuses_a_queued_write_as_output_does() {
    let password = b"\x1b[H\x1b[2Jlogin: ops\r\nPassword: ";
    let prompt = b"\x1b[H\x1b[2J$ ";
    for (on_source, pictured_on_source, screen) in [
        (true, true, &password[..]),
        (true, true, &prompt[..]),
        (false, true, &password[..]),
        (false, true, &prompt[..]),
        (false, false, &password[..]),
    ] {
        for blocking in [false, true] {
            let mut outcomes = Vec::new();
            for pictured in [false, true] {
                let world = world();
                let (source, output, mut source_input) = gate_stream_with_input(&world, false);
                let (peer, peer_output, mut peer_input) = gate_stream_with_input(&world, false);
                output
                    .send(TerminalEvent::Output(b"$ ec".to_vec()))
                    .await
                    .unwrap();
                shown(&world, source, b"$ ec").await;
                let seen = world.sessions.received(source).unwrap();
                let (target, input) = if on_source {
                    (source, &mut source_input)
                } else {
                    (peer, &mut peer_input)
                };
                let (shows, shown_on) = if pictured_on_source {
                    (&output, source)
                } else {
                    (&peer_output, peer)
                };
                let writing = world.agents.write_input(
                    target,
                    "ho ".into(),
                    None,
                    vec![guard(source, 0, Some(seen))],
                );
                tokio::pin!(writing);
                let message = tokio::select! {
                    biased;
                    result = &mut writing => panic!("returned before handoff: {result:?}"),
                    message = input.recv() => message.unwrap(),
                };
                if pictured {
                    paint_screen(&world, shown_on, shows, screen).await;
                } else {
                    shows
                        .send(TerminalEvent::Output(screen.to_vec()))
                        .await
                        .unwrap();
                    shown(&world, shown_on, &screen[screen.len() - 2..]).await;
                }
                let sent = if blocking {
                    let (_, delivery) = message.split_delivery();
                    delivery
                        .unwrap()
                        .poll_start::<()>(|| std::task::Poll::Ready(()), |()| true)
                        == std::task::Poll::Ready(Some(()))
                } else {
                    message.at_writer().is_some()
                };
                let result = writing
                    .await
                    .unwrap()
                    .map_err(|refused| refused.skip.refusal);
                outcomes.push((result, sent));
            }
            let case = format!(
                "{} to {}, at {}, blocking {blocking}",
                String::from_utf8_lossy(screen),
                if on_source { "the source" } else { "the peer" },
                if pictured_on_source {
                    "the source"
                } else {
                    "the peer"
                },
            );
            assert!(outcomes[0].0.is_err(), "{case}: output");
            assert_eq!(outcomes[1], outcomes[0], "{case}: a picture");
        }
    }
}

/// Lets a guarded write out or not, at a writer that cannot block or at one
/// that can.
fn decide(message: crate::ports::TerminalInput, blocking: bool) -> bool {
    if blocking {
        let (_, delivery) = message.split_delivery();
        delivery
            .unwrap()
            .poll_start::<()>(|| std::task::Poll::Ready(()), |()| true)
            == std::task::Poll::Ready(Some(()))
    } else {
        message.at_writer().is_some()
    }
}

/// A picture of `screen` that the session paints and that has not ended.
async fn start_painting(
    world: &World,
    id: SessionId,
    output: &mpsc::Sender<TerminalEvent>,
    screen: &[u8],
) {
    use crate::ports::Repaint;
    let mark = b"\x1b]7501;state=clear\x1b\\\x1b]7501;state=idle:app=sh\x1b\\";
    for paint in [
        Repaint::Start { fresh: true },
        Repaint::Bytes([screen, &mark[..]].concat()),
    ] {
        output.send(TerminalEvent::Repaint(paint)).await.unwrap();
    }
    tokio::time::timeout(Duration::from_secs(5), async {
        while !world.sessions.picture_pending(id).unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the session paints the picture");
}

/// Ends the picture being painted, once the session has its end.
async fn end_painting(
    world: &World,
    id: SessionId,
    output: &mpsc::Sender<TerminalEvent>,
    same: bool,
) {
    use crate::ports::Repaint;
    output
        .send(TerminalEvent::Repaint(Repaint::End { same }))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while world.sessions.picture_pending(id).unwrap() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the picture ended");
}

/// A completion queued at `$ ec`, with a secret or a new prompt pictured on the
/// pane it goes to or the one it was decided at, at both kinds of writer.
#[tokio::test]
async fn a_queued_write_is_refused_while_a_picture_is_painted_and_checked_after_it() {
    let password = b"\x1b[H\x1b[2Jlogin: ops\r\nPassword: ";
    let prompt = b"\x1b[H\x1b[2Jnew$ ";
    for (on_source, pictured_on_source, screen) in [
        (true, true, &password[..]),
        (true, true, &prompt[..]),
        (false, true, &password[..]),
        (false, true, &prompt[..]),
        (false, false, &password[..]),
        (false, false, &prompt[..]),
    ] {
        for blocking in [false, true] {
            for ended in [false, true] {
                let world = world();
                let (source, output, mut source_input) = gate_stream_with_input(&world, false);
                let (peer, peer_output, mut peer_input) = gate_stream_with_input(&world, false);
                output
                    .send(TerminalEvent::Output(b"$ ec".to_vec()))
                    .await
                    .unwrap();
                shown(&world, source, b"$ ec").await;
                let seen = world.sessions.received(source).unwrap();
                let (target, input) = if on_source {
                    (source, &mut source_input)
                } else {
                    (peer, &mut peer_input)
                };
                let (shows, shown_on) = if pictured_on_source {
                    (&output, source)
                } else {
                    (&peer_output, peer)
                };
                let writing = world.agents.write_input(
                    target,
                    "ho ".into(),
                    None,
                    vec![guard(source, 0, Some(seen))],
                );
                tokio::pin!(writing);
                let message = tokio::select! {
                    biased;
                    result = &mut writing => panic!("returned before handoff: {result:?}"),
                    message = input.recv() => message.unwrap(),
                };
                start_painting(&world, shown_on, shows, screen).await;
                if ended {
                    end_painting(&world, shown_on, shows, false).await;
                }
                let sent = decide(message, blocking);
                let result = writing
                    .await
                    .unwrap()
                    .map_err(|refused| refused.skip.refusal);
                let case = format!(
                    "{} to {}, at {}, blocking {blocking}, ended {ended}",
                    String::from_utf8_lossy(screen),
                    if on_source { "the source" } else { "the peer" },
                    if pictured_on_source {
                        "the source"
                    } else {
                        "the peer"
                    },
                );
                if !ended {
                    assert_eq!((result, sent), (Err(Refusal::PromptMoved), false), "{case}");
                } else if pictured_on_source || screen == password {
                    assert!(result.is_err() && !sent, "{case}: {result:?}");
                } else {
                    // A new prompt on a pane decided at no line of: as output.
                    assert_eq!((result, sent), (Ok(()), true), "{case}");
                }
            }
        }
    }
}

/// The source and the target are painted at once.
#[tokio::test]
async fn a_write_waits_for_the_end_of_every_picture_of_its_panes() {
    let world = world();
    let (source, output, _source_input) = gate_stream_with_input(&world, false);
    let (peer, peer_output, mut peer_input) = gate_stream_with_input(&world, false);
    output
        .send(TerminalEvent::Output(b"$ ec".to_vec()))
        .await
        .unwrap();
    shown(&world, source, b"$ ec").await;
    let seen = world.sessions.received(source).unwrap();
    let guards = vec![guard(source, 0, Some(seen))];
    start_painting(&world, source, &output, b"$ ec").await;
    start_painting(&world, peer, &peer_output, b"$ ").await;
    for ((id, output), ended) in [((source, &output), false), ((peer, &peer_output), true)] {
        let writing = world
            .agents
            .write_input(peer, "ho ".into(), None, guards.clone());
        tokio::pin!(writing);
        let message = tokio::select! {
            biased;
            result = &mut writing => panic!("returned before handoff: {result:?}"),
            message = peer_input.recv() => message.unwrap(),
        };
        end_painting(&world, id, output, true).await;
        let sent = decide(message, false);
        let result = writing
            .await
            .unwrap()
            .map_err(|refused| refused.skip.refusal);
        if ended {
            assert_eq!((result, sent), (Ok(()), true), "both ended");
        } else {
            assert_eq!(
                (result, sent),
                (Err(Refusal::PromptMoved), false),
                "one ended"
            );
        }
    }
}

#[tokio::test]
async fn output_that_asks_for_no_secret_lets_the_write_out() {
    assert_eq!(
        write_while_shown(b"$ echo password for ops:\r\npassword for ops:\r\n$ ").await,
        (Ok(()), true)
    );
}

#[tokio::test]
async fn a_write_that_reaches_its_writer_late_is_busy() {
    tokio::time::pause();
    let world = world();
    let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
    let (result, ()) = tokio::join!(
        world
            .agents
            .write_input(id, "ls\r".into(), None, Vec::new()),
        async {
            let message = receiver.recv().await.unwrap();
            tokio::time::advance(HANDOFF + Duration::from_millis(1)).await;
            assert!(message.at_writer().is_none(), "refused at the writer");
        }
    );
    assert_eq!(result.unwrap().unwrap_err().skip.refusal, Refusal::Busy);
}

#[tokio::test]
async fn a_busy_confirmed_answer_keeps_its_confirmation_for_one_retry() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut input) = gate_stream_with_input(&world, true);
    idle_agent(&world, &web, id.get());
    reports(
        &world,
        id.get(),
        2,
        StatusState::Blocked(Some(InputKind::Permission)),
    );
    let offer = offered(&world, id);
    // A manual key is still being written: the answer does not queue
    // behind it.
    world
        .sessions
        .write_text(id, "manual".into())
        .await
        .unwrap();
    let prior = input.recv().await.unwrap().at_writer().unwrap();
    let busy = world
        .agents
        .write_input(id, "yes\r".into(), Some(&offer), Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(busy.skip.refusal, Refusal::Busy);
    drop(prior);
    // Nor at a transport that cannot take it now.
    let (result, ()) = tokio::join!(
        world
            .agents
            .write_input(id, "yes\r".into(), Some(&offer), Vec::new()),
        async {
            let (_, delivery) = input.recv().await.unwrap().split_delivery();
            let refused = delivery
                .unwrap()
                .poll_start(|| std::task::Poll::<()>::Pending, |()| false);
            assert_eq!(refused, std::task::Poll::Ready(None));
        }
    );
    assert_eq!(result.unwrap().unwrap_err().skip.refusal, Refusal::Busy);
    assert_eq!(world.agents.gate_input(id, Some(&offer)), Ok(()));
    // A writer can be ready without sending a byte. Its error still
    // reaches the adapter and the same live prompt can be retried.
    for attempt in [Ok(0usize), Err(())] {
        let (result, first) = tokio::join!(
            world
                .agents
                .write_input(id, "yes\r".into(), Some(&offer), Vec::new()),
            async {
                let (_, delivery) = input.recv().await.unwrap().split_delivery();
                delivery.unwrap().poll_start(
                    || std::task::Poll::Ready(attempt),
                    |n| matches!(n, Ok(n) if *n > 0),
                )
            }
        );
        assert_eq!(first, std::task::Poll::Ready(Some(attempt)));
        assert_eq!(result.unwrap().unwrap_err().skip.refusal, Refusal::Failed);
        assert_eq!(world.agents.gate_input(id, Some(&offer)), Ok(()));
    }
    let (result, sent) = tokio::join!(
        world
            .agents
            .write_input(id, "yes\r".into(), Some(&offer), Vec::new()),
        async { input.recv().await.unwrap().at_writer().unwrap().0 }
    );
    assert_eq!(result.unwrap(), Ok(()));
    assert!(matches!(sent, crate::ports::TerminalInput::Text(s) if s == "yes\r"));
    assert_eq!(refusal_with(&world, id, &offer), Refusal::Changed);
}

/// The confirmation offered for `id`'s current prompt.
fn offered(world: &World, id: SessionId) -> InputConfirmation {
    world
        .agents
        .gate_input(id, None)
        .unwrap_err()
        .confirmation
        .unwrap()
}

/// Why `id` refuses input confirmed with `offer`.
fn refusal_with(world: &World, id: SessionId, offer: &InputConfirmation) -> Refusal {
    world
        .agents
        .gate_input(id, Some(offer))
        .unwrap_err()
        .skip
        .refusal
}

#[tokio::test(start_paused = true)]
async fn a_confirmation_allows_exactly_one_send_to_that_session() {
    let world = world();
    let web = host("web");
    let (first, _one, mut receiver) = gate_stream_with_input(&world, true);
    let (second, _two) = open_gate_stream(&world, true);
    let waiting = idle_agent(&world, &web, first.get());
    let _other = idle_agent(&world, &web, second.get());
    assert!(
        world
            .agents
            .gate_input(first, None)
            .unwrap_err()
            .confirmation
            .is_none()
    );
    reports(
        &world,
        first.get(),
        2,
        StatusState::Blocked(Some(InputKind::Permission)),
    );
    let offer = offered(&world, first);
    assert_eq!(offer.key, waiting);
    let blocked = world
        .agents
        .write_input(first, "unexpected".into(), None, Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(blocked.skip.refusal, Refusal::NeedsInput);
    assert!(receiver.try_recv().is_err());
    assert_eq!(refusal_with(&world, second, &offer), Refusal::Changed);
    assert_eq!(world.agents.gate_input(first, Some(&offer)), Ok(()));
    // Concurrent callers race the same offer; only one may enqueue.
    let (left, right, input) = tokio::join!(
        world
            .agents
            .write_input(first, "one".into(), Some(&offer), Vec::new()),
        world
            .agents
            .write_input(first, "two".into(), Some(&offer), Vec::new()),
        async { receiver.recv().await.unwrap().at_writer().unwrap().0 }
    );
    assert_ne!(left.unwrap().is_ok(), right.unwrap().is_ok());
    assert!(matches!(input, crate::ports::TerminalInput::Text(_)));
    assert!(receiver.try_recv().is_err());
    assert_eq!(refusal_with(&world, first, &offer), Refusal::Changed);
    let next = offered(&world, first);
    reports(&world, first.get(), 3, StatusState::Working);
    let changed = world.agents.gate_input(first, Some(&next)).unwrap_err();
    assert_eq!(changed.skip.refusal, Refusal::Changed);
    assert!(changed.confirmation.is_none());
    reports(&world, first.get(), 4, StatusState::Blocked(None));
    let question = offered(&world, first);
    reports(
        &world,
        first.get(),
        5,
        StatusState::Blocked(Some(InputKind::Permission)),
    );
    let changed = world
        .agents
        .write_input(first, "outdated".into(), Some(&question), Vec::new())
        .await
        .unwrap()
        .unwrap_err();
    assert!(receiver.try_recv().is_err());
    assert_eq!(changed.skip.refusal, Refusal::Changed);
    let latest = changed.confirmation.unwrap();
    lost_output(&world, first.get());
    let stale = world.agents.gate_input(first, Some(&latest)).unwrap_err();
    assert_eq!(stale.skip.refusal, Refusal::Changed);
    assert!(stale.confirmation.is_none());
    world.sessions.close(first).unwrap();
    assert_eq!(refusal_with(&world, first, &latest), Refusal::Gone);
}

#[tokio::test]
async fn cancel_publishes_the_first_new_confirmation_even_if_the_status_repeats() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut input) = gate_stream_with_input(&world, true);
    let key = idle_agent(&world, &web, id.get());
    reports(&world, id.get(), 2, StatusState::Working);
    let mut list = world.agents.subscribe();
    assert!(matches!(list.next().await, Some(ListEvent::Rows(_))));
    let (sent, _) = tokio::join!(world.agents.cancel(&key), async {
        input.recv().await.unwrap().at_writer().unwrap().0
    });
    sent.unwrap();
    // The report from before the Cancel, again: the list hears of no fresh one.
    reports(&world, id.get(), 2, StatusState::Working);
    let Some(ListEvent::Change(AgentChange::Row(old, _))) = list.next().await else {
        panic!("expected the old report");
    };
    assert_eq!(old.cancel_report, 0);
    reports(&world, id.get(), 3, StatusState::Working);
    let Some(ListEvent::Change(AgentChange::Row(confirmed, _))) = list.next().await else {
        panic!("expected a fresh report after Cancel");
    };
    assert_eq!(confirmed.cancel_report, 1);
    assert_eq!(confirmed.state.activity(), Activity::Working);
    reports(&world, id.get(), 4, StatusState::Working);
    assert_eq!(row(&world.agents, &key).cancel_report, 1);
}

#[tokio::test]
async fn attention_edges_travel_with_the_published_row_and_never_replay_on_subscribe() {
    async fn next_edge(stream: &mut AgentList) -> Option<Notice> {
        let Some(ListEvent::Change(AgentChange::Row(_, edge))) = stream.next().await else {
            panic!("expected a live row");
        };
        edge
    }

    let world = world();
    let web = host("web");
    let key = idle_agent(&world, &web, 1);
    let mut stream = world.agents.subscribe();
    assert!(matches!(stream.next().await, Some(ListEvent::Rows(_))));

    reports(&world, 1, 2, StatusState::Working);
    assert_eq!(next_edge(&mut stream).await, None);
    reports(&world, 1, 3, StatusState::Error);
    assert_eq!(next_edge(&mut stream).await, Some(Notice::Failed));
    let mut late = world.agents.subscribe();
    let Some(ListEvent::Rows(rows)) = late.next().await else {
        panic!("expected baseline")
    };
    assert!(rows[0].unseen);

    let mut failed = rows[0].clone();
    let observation = AttentionObservation::from(&failed);
    for (desktop, phone, expected) in [
        (false, false, None),
        (true, false, Some(Notice::Failed)),
        (false, true, Some(Notice::Failed)),
    ] {
        failed.unseen = desktop;
        failed.phone_unseen = phone;
        assert_eq!(observation.edge(None, &failed), expected);
    }

    // A seen update and a working row can still carry the last failed result.
    world.agents.seen(&key).unwrap();
    assert_eq!(next_edge(&mut stream).await, None);
    reports(&world, 1, 4, StatusState::Working);
    assert_eq!(next_edge(&mut stream).await, None);
}

/// What is reported during a screen gap is told once the screen is read
/// again, and a redraw alone tells nothing.
#[tokio::test]
async fn a_report_made_during_a_screen_gap_is_told_once_the_screen_is_read() {
    async fn edge(list: &mut AgentList) -> Option<Notice> {
        let Some(ListEvent::Change(AgentChange::Row(_, edge))) = list.next().await else {
            panic!("expected a live row");
        };
        edge
    }

    let world = world();
    let web = host("web");
    let asks = StatusState::Blocked(Some(InputKind::Permission));
    let mut list = world.agents.subscribe();
    assert!(matches!(list.next().await, Some(ListEvent::Rows(_))));

    for (id, end, told) in [
        (1, asks, Notice::NeedsInput),
        (2, StatusState::Error, Notice::Failed),
        (3, StatusState::Done, Notice::Completed),
    ] {
        started(&world, &web, id);
        // The record and its stream are two changes.
        assert_eq!(edge(&mut list).await, None);
        assert_eq!(edge(&mut list).await, None);
        reports(&world, id, 1, StatusState::Working);
        assert_eq!(edge(&mut list).await, None);
        lost_output(&world, id);
        assert_eq!(edge(&mut list).await, None, "{end:?}");
        reports(&world, id, 2, end);
        assert_eq!(edge(&mut list).await, None, "{end:?} while stale");
        let redraw = || {
            world
                .agents
                .pane(SessionId::new(id), &PaneSignal::Redrawn)
                .unwrap();
        };
        redraw();
        assert_eq!(edge(&mut list).await, Some(told), "{end:?}");
        lost_output(&world, id);
        assert_eq!(edge(&mut list).await, None, "{end:?}");
        redraw();
        assert_eq!(edge(&mut list).await, None, "{end:?} redrawn again");
    }

    // A redraw drops the question's text, which makes no new request of it.
    // A later turn's request made during a gap is one, with or without text.
    let stream = SessionId::new(4);
    started(&world, &web, 4);
    assert_eq!(edge(&mut list).await, None);
    assert_eq!(edge(&mut list).await, None);
    let signal = |signal: PaneSignal| world.agents.pane(stream, &signal).unwrap();
    signal(PaneSignal::Question {
        evidence: Evidence::Osc7501(stamp(1), asks),
        question: tauminus_domain::osc_status::AgentQuestion {
            text: "Run?".into(),
            keys: vec![],
        },
    });
    assert_eq!(edge(&mut list).await, Some(Notice::NeedsInput));
    signal(PaneSignal::Gap);
    assert_eq!(edge(&mut list).await, None);
    signal(PaneSignal::Redrawn);
    assert_eq!(edge(&mut list).await, None, "the same question");
    signal(PaneSignal::Gap);
    assert_eq!(edge(&mut list).await, None);
    for (seq, state) in [(2, StatusState::Working), (3, asks)] {
        reports(&world, 4, seq, state);
        assert_eq!(edge(&mut list).await, None);
    }
    signal(PaneSignal::Redrawn);
    assert_eq!(edge(&mut list).await, Some(Notice::NeedsInput), "a new one");
}

#[tokio::test]
async fn a_question_changed_at_the_same_host_time_has_a_new_attention_edge() {
    let world = world();
    started(&world, &host("web"), 1);
    let mut list = world.agents.subscribe();
    assert!(matches!(list.next().await, Some(ListEvent::Rows(_))));
    for (seq, text, keys) in [
        (1, "First?", vec![]),
        (2, "Second?", vec![]),
        (3, "Second?", vec![('y', "Yes".into())]),
    ] {
        let question = tauminus_domain::osc_status::AgentQuestion {
            text: text.into(),
            keys,
        };
        world
            .agents
            .pane(
                SessionId::new(1),
                &PaneSignal::Question {
                    evidence: Evidence::Osc7501(
                        Stamp {
                            seq,
                            at: HostTime(100),
                        },
                        StatusState::Blocked(Some(InputKind::Question)),
                    ),
                    question: question.clone(),
                },
            )
            .unwrap();
        let Some(ListEvent::Change(AgentChange::Row(row, edge))) = list.next().await else {
            panic!("expected question change");
        };
        assert_eq!(row.question, Some((HostTime(100), question)));
        assert_eq!(edge, Some(Notice::NeedsInput));
    }
}

#[tokio::test]
async fn the_list_streams_every_row_then_one_change_per_update() {
    let world = world();
    let web = host("web");
    let first = idle_agent(&world, &web, 1);
    let mut list = world.agents.subscribe();
    let Some(ListEvent::Rows(rows)) = list.next().await else {
        panic!("rows first");
    };
    assert_eq!(rows.len(), 1);

    reports(&world, 1, 2, StatusState::Working);
    let Some(ListEvent::Change(AgentChange::Row(row, _))) = list.next().await else {
        panic!("a change");
    };
    assert_eq!(row.key, first);
    assert_eq!(row.state.activity(), Activity::Working);

    world.agents.remove(&first).unwrap();
    assert_eq!(
        list.next().await,
        Some(ListEvent::Change(AgentChange::Removed(first)))
    );

    // A subscriber far behind gets every row again.
    let second = start(&world, &web);
    for _ in 0..=CHANGES {
        world.agents.seen(&second).unwrap();
    }
    let Some(ListEvent::Rows(rows)) = list.next().await else {
        panic!("rows again");
    };
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].key, second);
}

#[tokio::test]
async fn a_finished_turn_is_unseen_until_this_device_shows_it() {
    let world = world();
    let web = host("web");
    let key = idle_agent(&world, &web, 1);
    reports(&world, 1, 2, StatusState::Working);
    reports(&world, 1, 3, StatusState::Done);
    assert!(row(&world.agents, &key).unseen);
    let serial = row(&world.agents, &key).state.result_serial();
    assert!(
        !world
            .agents
            .seen_on(&key, crate::state::DeviceClass::Phone, Some(serial - 1))
            .unwrap()
    );
    assert!(row(&world.agents, &key).phone_unseen);
    assert!(
        world
            .agents
            .seen_on(&key, crate::state::DeviceClass::Phone, Some(serial))
            .unwrap()
    );
    assert!(!row(&world.agents, &key).phone_unseen);
    assert!(row(&world.agents, &key).unseen);
    world.agents.seen(&key).unwrap();
    assert!(!row(&world.agents, &key).unseen);
}

/// The start order is given once, when a record is made: it rises with each
/// record, a snapshot of the rows (a map, in no set order) carries it, and
/// nothing that changes a row moves it. A record made after one went takes a
/// number past every earlier one.
#[tokio::test]
async fn the_start_order_rises_with_each_record_and_never_changes() {
    let world = world();
    let web = host("web");
    let keys: Vec<_> = (1..=5).map(|id| started(&world, &web, id)).collect();
    let order_of = |key: &SessionKey| row(&world.agents, key).order;
    let made: Vec<_> = keys.iter().map(order_of).collect();
    assert!(made.windows(2).all(|pair| pair[0] < pair[1]), "{made:?}");
    // Sorting a snapshot by it gives the order the sessions started in,
    // whatever order the map hands the rows out in.
    let mut rows = world.agents.rows();
    rows.sort_by(|a, b| a.order.cmp(&b.order));
    let sorted: Vec<SessionKey> = rows.into_iter().map(|row| row.key).collect();
    assert_eq!(sorted, keys);

    // Evidence, a seen and a stale mark change the row, not its order.
    shows(&world, 2, 1, ScreenReport::Working);
    world.agents.seen(&keys[1]).unwrap();
    lost_output(&world, 4);
    let after: Vec<_> = keys.iter().map(order_of).collect();
    assert_eq!(after, made);

    // A record that goes leaves a gap; the next one is newer than every other.
    world.agents.remove(&keys[0]).unwrap();
    let next = started(&world, &web, 6);
    assert!(order_of(&next) > made[4]);
    assert_eq!(
        keys[1..].iter().map(order_of).collect::<Vec<_>>(),
        made[1..]
    );
}

#[tokio::test]
async fn cancel_requires_a_current_active_task() {
    let world = world();
    let web = host("web");
    let (id, _stream, mut input) = gate_stream_with_input(&world, true);
    let key = started(&world, &web, id.get());
    let mut cancels = async || {
        tokio::select! {
            biased;
            result = world.agents.cancel(&key) => result.is_ok(),
            Some(message) = input.recv() => message.at_writer().is_some(),
        }
    };
    assert_eq!(
        row(&world.agents, &key).state.activity(),
        Activity::Starting
    );
    assert!(cancels().await);
    shows(&world, id.get(), 1, ScreenReport::Working);
    assert!(cancels().await);
    shows(&world, id.get(), 2, ScreenReport::NeedsInput(None));
    assert!(cancels().await);
    shows(&world, id.get(), 3, ScreenReport::Idle);
    assert!(!cancels().await);
    shows(&world, id.get(), 4, ScreenReport::Working);
    world.agents.stream_lost(id);
    assert!(!cancels().await);
}

#[tokio::test]
async fn a_key_with_a_record_is_an_agent_session_and_one_without_is_not() {
    let world = world();
    let web = host("web");
    let key = start(&world, &web);
    assert!(world.agents.is_agent(&key));
    assert!(!world.agents.is_agent(&key_on(&web, 42)));
    world.agents.remove(&key).unwrap();
    assert!(!world.agents.is_agent(&key));
}

mod streams {
    use std::sync::Mutex;

    use super::*;
    use crate::ports::{OutputTap, PaneSignal, ScreenModel};
    use tauminus_domain::TerminalSize;

    struct Quiet;

    impl OutputSink for Quiet {
        fn send_output(&self, _: u64, _batch: Vec<u8>) -> Result<(), SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _code: Option<u32>) {}
    }

    impl Terminator for Quiet {
        fn terminate(&self) {}
    }

    /// A screen model that keeps what it was asked and the way to its signals.
    #[derive(Default)]
    struct Screens {
        watched: Mutex<Vec<(HostRef, String)>>,
        signals: Mutex<Vec<mpsc::Sender<PaneSignal>>>,
    }

    struct NoTap;

    impl OutputTap for NoTap {
        fn output(&self, _: &[u8]) {}
        fn resize(&self, _: TerminalSize) {}
        fn end(&self) {}
    }

    impl ScreenModel for Screens {
        fn watch(
            &self,
            host: &HostRef,
            agent: &str,
            _size: TerminalSize,
            signals: mpsc::Sender<PaneSignal>,
            _status: Arc<crate::pane_status::PaneStatus>,
        ) -> Arc<dyn OutputTap> {
            self.watched
                .lock()
                .unwrap()
                .push((host.clone(), agent.to_owned()));
            self.signals.lock().unwrap().push(signals);
            Arc::new(NoTap)
        }

        fn read(
            &self,
            _host: &HostRef,
            _agent: &str,
            _from: crate::ports::ScreenCheckpoint,
            _signals: mpsc::Sender<PaneSignal>,
        ) -> Arc<dyn OutputTap> {
            unreachable!("a managed pane is not read from a checkpoint")
        }
    }

    fn size() -> TerminalSize {
        TerminalSize::new(100, 30).unwrap()
    }

    /// A made-up session of the manager, flagged as an agent's.
    fn open(world: &World) -> SessionId {
        let (events_tx, events) = mpsc::channel(8);
        let (input, input_rx) = mpsc::channel(8);
        let stream = TerminalStream {
            input,
            events,
            terminator: Box::new(Quiet),
        };
        let meta = SessionMeta {
            agent: true,
            ..SessionMeta::local()
        };
        // The stream stays open for the whole test: its ends are not dropped.
        std::mem::forget(events_tx);
        std::mem::forget(input_rx);
        world
            .sessions
            .attach(world.sessions.reserve().unwrap(), stream, Quiet, meta)
    }

    async fn until(what: &str, mut done: impl FnMut() -> bool) {
        for _ in 0..400 {
            if done() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("{what}");
    }

    #[tokio::test]
    async fn a_plain_agent_starts_attached_and_leaves_when_its_pty_ends() {
        let world = world();
        let host = HostRef::Local;
        let screens = Screens::default();
        let token = LaunchToken::from_bytes([1; 16]);
        let key = world.agents.reserve_plain(&host, &token);
        world
            .agents
            .record_plain(
                request(&host),
                key.clone(),
                token,
                Some(AgentRef::parse("known-thread").unwrap()),
                None,
            )
            .unwrap();
        assert_eq!(
            row(&world.agents, &key).state.activity(),
            Activity::Starting
        );
        assert_eq!(
            row(&world.agents, &key).conversation.unwrap().as_str(),
            "known-thread"
        );
        let session = open(&world);
        world
            .agents
            .stream_started(&key, session, &StreamHandle::default(), &screens, size())
            .unwrap();
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        world.agents.stream_ended(session);
        assert_eq!(world.agents.rows().len(), 0);
    }

    #[tokio::test]
    async fn plain_cancel_writes_escape_only_to_the_requested_pty_and_waits_for_evidence() {
        use tauminus_domain::agent_status::TurnResult;
        let world = world();
        let host = HostRef::Local;
        let screens = Screens::default();
        let token = LaunchToken::from_bytes([2; 16]);
        let key = world.agents.reserve_plain(&host, &token);
        world
            .agents
            .record_plain(request(&host), key.clone(), token.clone(), None, None)
            .unwrap();
        let (session, _stream, mut receiver) = gate_stream_with_input(&world, true);
        let (_, _other_stream, mut other) = gate_stream_with_input(&world, true);
        world
            .agents
            .stream_started(&key, session, &StreamHandle::default(), &screens, size())
            .unwrap();
        reports(&world, session.get(), 1, StatusState::Working);
        let (sent, input) = tokio::join!(world.agents.cancel(&key), async {
            receiver.recv().await.unwrap().at_writer().unwrap().0
        });
        sent.unwrap();
        assert_eq!(input, crate::ports::TerminalInput::Text("\u{1b}".into()));
        assert!(other.try_recv().is_err());
        assert_eq!(row(&world.agents, &key).state.activity(), Activity::Working);
        assert_eq!(row(&world.agents, &key).cancel_report, 0);
        reports(&world, session.get(), 2, StatusState::Idle);
        assert_eq!(
            row(&world.agents, &key).state.result(),
            Some(TurnResult::Unconfirmed)
        );
        assert_eq!(row(&world.agents, &key).cancel_report, 1);
    }

    pub(super) fn offer_smart_question(
        world: &World,
        key: &SessionKey,
        session: SessionId,
        seq: u64,
        label: &str,
    ) -> u64 {
        use tauminus_domain::osc_status::{AgentQuestion, StatusState};

        world
            .agents
            .pane(
                session,
                &PaneSignal::Question {
                    evidence: Evidence::Osc7501(
                        Stamp {
                            seq,
                            at: HostTime(seq),
                        },
                        StatusState::Blocked(Some(InputKind::Question)),
                    ),
                    question: AgentQuestion {
                        text: "Choose".into(),
                        keys: vec![('y', label.to_owned())],
                    },
                },
            )
            .unwrap();
        row(&world.agents, key).state.prompt_revision()
    }

    #[tokio::test(start_paused = true)]
    async fn a_visible_restart_invalidates_answers_and_offers_even_with_a_live_question() {
        let world = world();
        let (id, _stream, mut input) = gate_stream_with_input(&world, true);
        let key = started(&world, &HostRef::Local, id.get());
        let first = offer_smart_question(&world, &key, id, 1, "First");
        let old = offered(&world, id);
        shows(&world, id.get(), 1, ScreenReport::Starting);
        assert_ne!(row(&world.agents, &key).state.prompt_revision(), first);
        assert_eq!(refusal_with(&world, id, &old), Refusal::Changed);
        let mut assert_blocked = async |revision| {
            let (answer, bytes) = tokio::join!(
                world.agents.answer_question(key.clone(), id, revision, 'y'),
                async { input.recv().await.unwrap().at_writer() },
            );
            assert!(answer.is_err() && bytes.is_none());
        };
        assert_blocked(first).await;
        let current = offer_smart_question(&world, &key, id, 2, "Second");
        assert_blocked(current).await;
        let refused = world.agents.gate_input(id, None).unwrap_err();
        assert_eq!(refused.skip.refusal, Refusal::Starting);
        assert!(refused.confirmation.is_none());
        shows(&world, id.get(), 2, ScreenReport::Idle);
        assert_ne!(row(&world.agents, &key).state.prompt_revision(), current);
        assert_ne!(offered(&world, id), old);
    }

    #[tokio::test(start_paused = true)]
    async fn only_cancel_can_queue_behind_an_answer() {
        use crate::ports::TerminalInput;
        use crate::session::SessionError;
        for blocking in [false, true] {
            let world = world();
            let (id, _stream, mut input) = gate_stream_with_input(&world, true);
            let key = started(&world, &HostRef::Local, id.get());
            let revision = offer_smart_question(&world, &key, id, 1, "Yes");
            let answer = || world.agents.answer_question(key.clone(), id, revision, 'y');
            let first = answer();
            let cancel = world.agents.cancel(&key);
            tokio::pin!(first, cancel);
            tokio::select! {
                biased;
                result = &mut first => panic!("answer before handoff: {result:?}"),
                result = answer() => assert!(result.is_err()),
                () = std::future::ready(()) => panic!("queued a second answer"),
            }
            tokio::select! {
                biased;
                result = &mut cancel => panic!("cancel before handoff: {result:?}"),
                () = std::future::ready(()) => {}
            }
            for key in ["y", "\x1b"] {
                let message = input.try_recv().unwrap();
                let (text, delivery) = message.clone().split_delivery();
                assert_eq!(text, TerminalInput::Text(key.into()));
                assert_eq!(delivery.unwrap().waits_for_output(), key == "y");
                assert!(matches!(
                    world.sessions.take_control(id),
                    Err(SessionError::ControlBusy)
                ));
                assert!(decide(message, blocking));
            }
            first.await.unwrap();
            cancel.await.unwrap();
            assert!(input.try_recv().is_err());
            world.sessions.take_control(id).unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_cancel_cannot_follow_another_controllers_write() {
        use crate::session::SessionError;
        for blocking in [false, true] {
            let world = world();
            let (id, _stream, mut input) = gate_stream_with_input(&world, true);
            let key = started(&world, &HostRef::Local, id.get());
            let peer = world.sessions.take_control(id).unwrap();
            world
                .sessions
                .write_from_peer(id, Some(&peer), b"x".to_vec())
                .await
                .unwrap();
            let message = input.try_recv().unwrap();
            let pending = message.clone();
            assert!(decide(message, blocking));
            assert!(matches!(
                world.sessions.take_local_control(id),
                Err(SessionError::ControlBusy)
            ));
            assert!(world.agents.cancel(&key).await.is_err());
            assert!(input.try_recv().is_err());
            drop(pending);
            world.sessions.take_local_control(id).unwrap();
        }
    }

    async fn check_smart_answer_state(
        world: &World,
        key: &SessionKey,
        session: SessionId,
        first: u64,
        receiver: &mut mpsc::Receiver<crate::ports::TerminalInput>,
    ) {
        use tauminus_domain::osc_status::StatusState;

        let initial = row(&world.agents, key).state;
        let stamp = Stamp {
            seq: 2,
            at: HostTime(2),
        };
        let permission = initial.apply(Evidence::Osc7501(
            stamp,
            StatusState::Blocked(Some(InputKind::Permission)),
        ));
        let screen = AgentState::launched(HostTime(1)).apply(Evidence::Screen(
            stamp,
            ScreenReport::NeedsInput(Some(InputKind::Question)),
        ));
        assert_eq!(permission.input_kind(), Some(InputKind::Permission));
        assert_eq!(screen.source(), Some(Source::Screen));
        // Keep the cached offered key in place to exercise each independent writer check.
        for (reason, state, revision, observed) in [
            ("cached revision", initial, first, first + 1),
            ("live revision", initial.question_changed(), first, first),
            (
                "stale",
                initial.mark_stale(),
                initial.mark_stale().prompt_revision(),
                initial.mark_stale().prompt_revision(),
            ),
            (
                "input kind",
                permission,
                permission.prompt_revision(),
                permission.prompt_revision(),
            ),
            (
                "source",
                screen,
                screen.prompt_revision(),
                screen.prompt_revision(),
            ),
        ] {
            {
                let mut book = world.agents.book();
                let record = book.records.get_mut(key).unwrap();
                record.state = state;
                record.question.as_mut().unwrap().0 = observed;
            }
            let (answer, bytes) = tokio::join!(
                world
                    .agents
                    .answer_question(key.clone(), session, revision, 'y'),
                async { receiver.recv().await.unwrap().at_writer() },
            );
            assert!(answer.is_err() && bytes.is_none(), "{reason}");
        }
        {
            let mut book = world.agents.book();
            let record = book.records.get_mut(key).unwrap();
            record.state = initial;
            record.question.as_mut().unwrap().0 = first;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn smart_answer_rechecks_the_question_at_the_receiving_writer_and_spends_it_once() {
        let world = world();
        let host = HostRef::Local;
        let token = LaunchToken::from_bytes([3; 16]);
        let key = world.agents.reserve_plain(&host, &token);
        world
            .agents
            .record_plain(request(&host), key.clone(), token.clone(), None, None)
            .unwrap();
        let (session, _stream, mut receiver) = gate_stream_with_input(&world, true);
        world.agents.attach(&key, session).unwrap();
        let first = offer_smart_question(&world, &key, session, 1, "First");
        check_smart_answer_state(&world, &key, session, first, &mut receiver).await;
        let (other, _other_stream, mut other_writer) = gate_stream_with_input(&world, true);
        let (wrong_stream, bytes) = tokio::join!(
            world.agents.answer_question(key.clone(), other, first, 'y'),
            async { other_writer.recv().await.unwrap().at_writer() },
        );
        assert!(wrong_stream.is_err() && bytes.is_none());
        assert!(receiver.try_recv().is_err());
        let (late, bytes) = tokio::join!(
            world
                .agents
                .answer_question(key.clone(), session, first, 'y'),
            async {
                let pending = receiver.recv().await.unwrap();
                tokio::time::advance(HANDOFF + Duration::from_millis(1)).await;
                pending.at_writer()
            },
        );
        assert!(late.is_err() && bytes.is_none());
        {
            let mut expect_refused = async |hotkey| {
                let (answer, input) = tokio::join!(
                    world
                        .agents
                        .answer_question(key.clone(), session, first, hotkey),
                    async { receiver.recv().await.unwrap().at_writer() },
                );
                assert!(answer.is_err());
                assert!(input.is_none());
            };
            expect_refused('z').await;
        }
        let (old, next) = tokio::join!(
            world
                .agents
                .answer_question(key.clone(), session, first, 'y'),
            async {
                let pending = receiver.recv().await.unwrap();
                let next = offer_smart_question(&world, &key, session, 2, "Second");
                assert!(pending.at_writer().is_none());
                next
            }
        );
        assert!(old.is_err());
        let (sent, data) = tokio::join!(
            world
                .agents
                .answer_question(key.clone(), session, next, 'y'),
            async { receiver.recv().await.unwrap().at_writer().unwrap().0 }
        );
        sent.unwrap();
        assert_eq!(data, crate::ports::TerminalInput::Text("y".into()));
        let (duplicate, ()) = tokio::join!(
            world
                .agents
                .answer_question(key.clone(), session, next, 'y'),
            async {
                assert!(receiver.recv().await.unwrap().at_writer().is_none());
            }
        );
        assert!(duplicate.is_err());
    }

    /// Whether the answer `revision` went out, decided at the writer after
    /// `between` ran.
    async fn answered(
        world: &World,
        key: &SessionKey,
        session: SessionId,
        revision: u64,
        receiver: &mut mpsc::Receiver<crate::ports::TerminalInput>,
        blocking: bool,
        between: impl AsyncFnOnce(),
    ) -> (bool, bool) {
        let answering = world
            .agents
            .answer_question(key.clone(), session, revision, 'y');
        tokio::pin!(answering);
        let message = tokio::select! {
            biased;
            result = &mut answering => panic!("returned before handoff: {result:?}"),
            message = receiver.recv() => message.unwrap(),
        };
        between().await;
        let sent = decide(message, blocking);
        (answering.await.is_ok(), sent)
    }

    /// A picture may replace the question on screen: its key is refused at
    /// both writers until the picture's end, then checked as before.
    #[tokio::test]
    async fn a_question_is_not_answered_while_a_picture_is_painted() {
        for blocking in [false, true] {
            let world = world();
            let host = HostRef::Local;
            let token = LaunchToken::from_bytes([3; 16]);
            let key = world.agents.reserve_plain(&host, &token);
            world
                .agents
                .record_plain(request(&host), key.clone(), token.clone(), None, None)
                .unwrap();
            // Not flagged as an agent's: that session would wait for its tap.
            let (session, output, mut input) = gate_stream_with_input(&world, false);
            world.agents.attach(&key, session).unwrap();
            let first = offer_smart_question(&world, &key, session, 1, "First");
            start_painting(&world, session, &output, b"Choose").await;
            let painted = answered(
                &world,
                &key,
                session,
                first,
                &mut input,
                blocking,
                async || {},
            )
            .await;
            assert_eq!(painted, (false, false), "the same, blocking {blocking}");
            end_painting(&world, session, &output, true).await;
            let ended = answered(
                &world,
                &key,
                session,
                first,
                &mut input,
                blocking,
                async || {},
            )
            .await;
            assert_eq!(ended, (true, true), "the same, blocking {blocking}");

            let second = offer_smart_question(&world, &key, session, 2, "Second");
            start_painting(&world, session, &output, b"Choose").await;
            let mut third = 0;
            let replaced = answered(
                &world,
                &key,
                session,
                second,
                &mut input,
                blocking,
                async || {
                    third = offer_smart_question(&world, &key, session, 3, "Third");
                },
            )
            .await;
            assert_eq!(replaced, (false, false), "replaced, blocking {blocking}");
            end_painting(&world, session, &output, false).await;
            let old = answered(
                &world,
                &key,
                session,
                second,
                &mut input,
                blocking,
                async || {},
            )
            .await;
            assert_eq!(old, (false, false), "replaced, blocking {blocking}");
            let new = answered(
                &world,
                &key,
                session,
                third,
                &mut input,
                blocking,
                async || {},
            )
            .await;
            assert_eq!(new, (true, true), "the new one, blocking {blocking}");
        }
    }

    /// A child's question of the same kind hides the root's: the keys the root
    /// offered are refused at dispatch.
    #[tokio::test]
    async fn a_child_question_withdraws_the_roots_keys() {
        use tauminus_domain::osc_status::{OscSignal, StatusChange, StatusRecords, parse_osc};

        let world = world();
        let host = HostRef::Local;
        let token = LaunchToken::from_bytes([3; 16]);
        let key = world.agents.reserve_plain(&host, &token);
        world
            .agents
            .record_plain(request(&host), key.clone(), token.clone(), None, None)
            .unwrap();
        let (session, _stream, mut receiver) = gate_stream_with_input(&world, true);
        world.agents.attach(&key, session).unwrap();
        let mut records = StatusRecords::default();
        let mut seq = 0;
        let mut report = |pairs: &str| {
            let payload = format!("7501;{pairs}:app=codex");
            let Some(OscSignal::Status(report)) = parse_osc(payload.as_bytes()) else {
                panic!("{pairs}");
            };
            records.apply(report, HostTime(100));
            for change in records.drain() {
                let StatusChange::Report { report, at, .. } = change else {
                    panic!("{change:?}");
                };
                seq += 1;
                let evidence = Evidence::Osc7501(Stamp { seq, at }, report.state);
                let signal = match report.question {
                    Some(question) => PaneSignal::Question { evidence, question },
                    None => PaneSignal::Evidence {
                        evidence,
                        rule: None,
                    },
                };
                world.agents.pane(session, &signal).unwrap();
            }
        };
        report("state=blocked:kind=question:msg=SGk:tauminuskeys=y.WWVz,n.Tm8");
        let asked = row(&world.agents, &key);
        assert_eq!(asked.question.unwrap().1.keys.len(), 2);
        let revision = asked.state.prompt_revision();
        let (answer, written) = tokio::join!(
            world
                .agents
                .answer_question(key.clone(), session, revision, 'y'),
            async {
                let pending = receiver.recv().await.unwrap();
                report("state=blocked:kind=question:id=a");
                let hidden = row(&world.agents, &key);
                assert_eq!(hidden.question, None);
                assert_ne!(hidden.state.prompt_revision(), revision);
                report("state=working");
                pending.at_writer()
            },
        );
        assert!(answer.is_err() && written.is_none());
    }

    #[tokio::test]
    async fn plain_cancel_refuses_a_stream_lost_before_its_writer_takes_the_key() {
        let world = world();
        let (session, _stream, mut writer) = gate_stream_with_input(&world, true);
        let key = started(&world, &HostRef::Local, session.get());
        let (sent, ()) = tokio::join!(world.agents.cancel(&key), async {
            let queued = writer.recv().await.unwrap();
            world.agents.stream_lost(session);
            assert!(queued.at_writer().is_none());
        });
        assert!(sent.is_err());
        assert_eq!(row(&world.agents, &key).cancel_report, 0);
    }

    /// A saved host's connection drops under a plain agent: the process may
    /// still run there, so its row stays with its last activity, marked
    /// stale. Only the end of the process removes the row.
    #[tokio::test]
    async fn a_plain_agent_whose_connection_is_lost_keeps_its_row_stale() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let token = LaunchToken::from_bytes([5; 16]);
        let key = world.agents.reserve_plain(&web, &token);
        world
            .agents
            .record_plain(request(&web), key.clone(), token, None, None)
            .unwrap();
        let session = open(&world);
        let (sink, id) = world.agents.sink(Quiet);
        id.set(session).unwrap();
        world
            .agents
            .stream_started(&key, session, &id, &screens, size())
            .unwrap();
        let signals = screens.signals.lock().unwrap()[0].clone();
        signals
            .send(PaneSignal::Evidence {
                evidence: Evidence::Screen(
                    Stamp {
                        seq: 1,
                        at: HostTime(100),
                    },
                    ScreenReport::Working,
                ),
                rule: None,
            })
            .await
            .unwrap();
        until("the status", || {
            row(&world.agents, &key).state.activity() == Activity::Working
        })
        .await;

        ended(&sink, true);

        let lost = row(&world.agents, &key);
        assert_eq!(lost.attached, None);
        assert!(lost.state.is_stale());
        assert_eq!(lost.state.activity(), Activity::Working);
        assert_eq!(world.agents.rows().len(), 1, "the row is retained");

        // A plain agent whose process exits leaves the list.
        let token = LaunchToken::from_bytes([6; 16]);
        let done = world.agents.reserve_plain(&web, &token);
        world
            .agents
            .record_plain(request(&web), done.clone(), token, None, None)
            .unwrap();
        let session = open(&world);
        let (sink, id) = world.agents.sink(Quiet);
        id.set(session).unwrap();
        world
            .agents
            .stream_started(&done, session, &id, &screens, size())
            .unwrap();
        ended(&sink, false);
        assert_eq!(
            world
                .agents
                .rows()
                .into_iter()
                .map(|row| row.key)
                .collect::<Vec<_>>(),
            [key]
        );
    }

    #[tokio::test]
    async fn an_attached_agent_shows_attached_and_its_screen_sets_its_status() {
        let world = world();
        let web = host("web");
        let screens = Screens::default();
        let key = start(&world, &web);
        assert_eq!(row(&world.agents, &key).attached, None);

        let session = open(&world);
        world
            .agents
            .stream_started(&key, session, &StreamHandle::default(), &screens, size())
            .unwrap();
        // The row is attached, and the model watches the pane of that agent on
        // that host.
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        assert_eq!(
            *screens.watched.lock().unwrap(),
            [(web.clone(), "claude-code".to_owned())]
        );

        // What the screen shows reaches the row: the status is not Unknown.
        let signals = screens.signals.lock().unwrap()[0].clone();
        signals
            .send(PaneSignal::Evidence {
                evidence: Evidence::Screen(
                    Stamp {
                        seq: 1,
                        at: HostTime(100),
                    },
                    ScreenReport::Working,
                ),
                rule: None,
            })
            .await
            .unwrap();
        until("the status", || {
            row(&world.agents, &key).state.activity() == Activity::Working
        })
        .await;
    }

    /// A sink whose view is gone: every output is refused.
    struct Closed;

    impl OutputSink for Closed {
        fn send_output(&self, _: u64, _batch: Vec<u8>) -> Result<(), SinkClosed> {
            Err(SinkClosed)
        }
        fn send_exit(&self, _code: Option<u32>) {}
    }

    /// The stream's end, as the session's pump tells it.
    fn ended<S: OutputSink>(sink: &StreamSink<S>, lost: bool) {
        sink.follower().unwrap().ended(crate::SessionEnd {
            lost,
            ..crate::SessionEnd::default()
        });
    }

    /// Starts an agent whose stream goes through a sink, as the launch does.
    fn start_through<S: OutputSink>(
        world: &World,
        screens: &Screens,
        inner: S,
    ) -> (SessionKey, SessionId, StreamSink<S>) {
        let key = start(world, &host("web"));
        let session = open(world);
        let (sink, id) = world.agents.sink(inner);
        id.set(session).unwrap();
        world
            .agents
            .stream_started(&key, session, &id, screens, size())
            .unwrap();
        (key, session, sink)
    }

    /// A view behind the stream's sink hears the recovery warning unchanged.
    #[test]
    fn a_wrapped_sink_forwards_the_recovery_warning() {
        struct Watch(Arc<Mutex<Option<String>>>);
        impl OutputSink for Watch {
            fn send_output(&self, _: u64, _batch: Vec<u8>) -> Result<(), SinkClosed> {
                Ok(())
            }
            fn send_exit(&self, _code: Option<u32>) {}
            fn send_recovery_lost(&self, warning: &str) {
                *self.0.lock().unwrap() = Some(warning.to_owned());
            }
        }
        const WARNING: &str = "process 4711 may still run";
        let direct = Watch(Arc::new(Mutex::new(None)));
        direct.send_recovery_lost(WARNING);
        assert_eq!(direct.0.lock().unwrap().as_deref(), Some(WARNING));
        let world = world();
        let seen = Arc::new(Mutex::new(None));
        let (sink, _) = world.agents.sink(Watch(Arc::clone(&seen)));
        sink.send_recovery_lost(WARNING);
        assert_eq!(seen.lock().unwrap().as_deref(), Some(WARNING));
    }

    /// The end of a stream no record shows changes nothing.
    #[tokio::test]
    async fn only_the_current_stream_s_end_changes_the_row() {
        let world = world();
        let screens = Screens::default();
        let (key, session, sink) = start_through(&world, &screens, Quiet);
        world.agents.stream_ended(SessionId::new(999));
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        ended(&sink, true);
        // The end of a stream that was lost does not take the kept row.
        world.agents.stream_ended(session);
        let lost = row(&world.agents, &key);
        assert_eq!(lost.attached, None);
        assert!(lost.state.is_stale());
    }

    /// The stream can end before the record shows it: after the session was
    /// made and before its id is known, or after the id and before the launch
    /// registered it. Either way no row is left attached to a stream that is
    /// gone.
    #[tokio::test]
    async fn a_stream_that_ends_before_it_is_registered_leaves_no_attached_row() {
        for (id_first, lost) in [(false, false), (false, true), (true, false), (true, true)] {
            let world = world();
            let screens = Screens::default();
            let key = start(&world, &host("web"));
            let session = open(&world);
            let (sink, id) = world.agents.sink(Quiet);
            if id_first {
                id.set(session).unwrap();
            }
            if lost {
                ended(&sink, true);
            } else {
                ended(&sink, false);
            }
            if !id_first {
                id.set(session).unwrap();
            }
            let started = world
                .agents
                .stream_started(&key, session, &id, &screens, size());
            assert!(
                matches!(started, Err(AgentError::NotFound)),
                "{id_first} {lost}: {started:?}"
            );
            let shown = world.agents.row(&key);
            assert_eq!(shown.is_some(), lost, "{id_first} {lost}");
            if let Some(shown) = shown {
                assert_eq!(shown.attached, None, "{id_first}");
                assert!(shown.state.is_stale(), "{id_first}");
            }
            assert!(screens.watched.lock().unwrap().is_empty());
        }
    }

    /// The agent goes on without its view: only the stream's end is its end.
    #[tokio::test]
    async fn an_output_the_view_refuses_keeps_the_row() {
        let world = world();
        let screens = Screens::default();
        let (key, session, sink) = start_through(&world, &screens, Closed);
        assert!(sink.send_output(0, vec![b'x']).is_err());
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        ended(&sink, false);
        assert!(world.agents.row(&key).is_none());
    }

    /// A report queued before its stream was lost cannot clear the staleness.
    #[tokio::test]
    async fn a_report_of_a_lost_stream_changes_nothing() {
        let world = world();
        let screens = Screens::default();
        let (key, session, sink) = start_through(&world, &screens, Quiet);
        shows(&world, session.get(), 1, ScreenReport::Working);
        ended(&sink, true);
        let lost = row(&world.agents, &key);
        for signal in [
            PaneSignal::Evidence {
                evidence: Evidence::Screen(
                    Stamp {
                        seq: 2,
                        at: HostTime(2),
                    },
                    ScreenReport::Idle,
                ),
                rule: None,
            },
            PaneSignal::Gap,
        ] {
            assert!(matches!(
                world.agents.pane(session, &signal),
                Err(AgentError::NotFound)
            ));
        }
        assert_eq!(row(&world.agents, &key), lost);
    }

    #[tokio::test]
    async fn the_65th_agent_can_reattach() {
        let world = world();
        let screens = Screens::default();
        let mut streams: Vec<_> = (0..65)
            .map(|_| start_through(&world, &screens, Quiet))
            .collect();
        let (key, session, sink) = streams.pop().unwrap();
        assert_eq!(row(&world.agents, &key).attached, Some(session));
        ended(&sink, true);
        assert_eq!(row(&world.agents, &key).attached, None);
        let next = open(&world);
        world
            .agents
            .stream_started(&key, next, &StreamHandle::default(), &screens, size())
            .unwrap();
        assert_eq!(row(&world.agents, &key).attached, Some(next));
    }
}

#[tokio::test(start_paused = true)]
async fn a_first_write_that_fails_or_takes_nothing_is_reported_as_failed() {
    for first in [Err(()), Ok(0_usize)] {
        let world = world();
        let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
        let (result, ()) = tokio::join!(
            world
                .agents
                .write_input(id, "ls\r".into(), None, Vec::new()),
            async {
                let (_, delivery) = receiver.recv().await.unwrap().split_delivery();
                let delivery = delivery.unwrap();
                let handed = delivery.poll_start(
                    || std::task::Poll::Ready(first),
                    |written| matches!(written, Ok(n) if *n > 0),
                );
                assert_eq!(handed, std::task::Poll::Ready(Some(first)));
            }
        );
        assert_eq!(
            result.unwrap().unwrap_err().skip.refusal,
            Refusal::Failed,
            "{first:?}"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_blocking_writer_that_fails_reports_failed_and_one_that_writes_reports_sent() {
    for fails in [true, false] {
        let world = world();
        let (id, _keep, mut receiver) = gate_stream_with_input(&world, false);
        let (result, ()) = tokio::join!(
            world
                .agents
                .write_input(id, "ls\r".into(), None, Vec::new()),
            async {
                let (_, delivery) = receiver.recv().await.unwrap().at_writer().unwrap();
                if fails {
                    delivery.unwrap().failed();
                }
            }
        );
        let result = result.unwrap();
        if fails {
            assert_eq!(result.unwrap_err().skip.refusal, Refusal::Failed);
        } else {
            assert_eq!(result, Ok(()));
        }
    }
}

#[tokio::test]
async fn session_info_keeps_the_rule_on_the_report_that_matched() {
    use crate::ports::RuleRef;
    let world = world();
    let web = host("web");
    let key = idle_agent(&world, &web, 42);
    reports(&world, 42, 100, StatusState::Idle);
    let signal = PaneSignal::Evidence {
        evidence: Evidence::Screen(
            Stamp {
                seq: 5,
                at: HostTime(10),
            },
            ScreenReport::Working,
        ),
        rule: Some(RuleRef {
            agent: "demo".into(),
            version: "7".into(),
            rule: "busy".into(),
            overridden: false,
        }),
    };
    world.agents.pane(SessionId::new(42), &signal).unwrap();
    let observed = row(&world.agents, &key);
    assert_eq!(observed.state.source(), Some(Source::Osc7501));
    let conflict = observed.state.disagreement().unwrap();
    assert!(conflict.stamp().at < observed.state.confirmed_at());
    assert!(observed.confirmed_rule.is_none());
    assert_eq!(observed.outranked_rule.unwrap().rule, "busy");
    reports(&world, 42, 101, StatusState::Idle);
    let confirmed = row(&world.agents, &key);
    assert!(confirmed.outranked_rule.is_none());
    assert!(confirmed.state.outranked().is_none());
    assert!(confirmed.state.disagreement().is_none());
}

#[tokio::test]
async fn session_info_receives_the_last_repeat_even_when_the_reports_stop() {
    let world = world();
    let web = host("web");
    let key = idle_agent(&world, &web, 42);
    let mut list = world.agents.subscribe();
    assert!(matches!(list.next().await, Some(ListEvent::Rows(_))));
    reports(&world, 42, 100, StatusState::Working);
    assert!(matches!(list.next().await, Some(ListEvent::Change(_))));
    for seq in 101..=110 {
        reports(&world, 42, seq, StatusState::Working);
    }
    let mut repeat = None;
    for _ in 101..=110 {
        repeat = list.next().await;
    }
    let Some(ListEvent::Change(AgentChange::Row(row, edge))) = repeat else {
        panic!("missing confirmation")
    };
    assert_eq!(row.key, key);
    assert_eq!(row.state.changed_at(), HostTime(100));
    assert_eq!(row.state.confirmed_at(), HostTime(110));
    assert_eq!(edge, None);

    reports(&world, 42, 901, StatusState::Error);
    let Some(ListEvent::Change(AgentChange::Row(failed, edge))) = list.next().await else {
        panic!("missing failed turn")
    };
    assert_eq!(failed.key, key);
    assert_eq!(edge, Some(Notice::Failed));
}

#[tokio::test]
async fn session_info_explains_the_visible_prompt_until_the_screen_clears() {
    use crate::ports::RuleRef;
    let world = world();
    let web = host("web");
    let stream = SessionId::new(42);
    let key = started(&world, &web, 42);
    let working = Evidence::Osc7501(
        Stamp {
            seq: 1,
            at: HostTime(50),
        },
        StatusState::Working,
    );
    world
        .agents
        .pane(
            stream,
            &PaneSignal::Evidence {
                evidence: working,
                rule: None,
            },
        )
        .unwrap();
    let prompt = Evidence::Screen(
        Stamp {
            seq: 1,
            at: HostTime(100),
        },
        ScreenReport::NeedsInput(Some(InputKind::Permission)),
    );
    let rule = RuleRef {
        agent: "demo".into(),
        version: "7".into(),
        rule: "permission".into(),
        overridden: false,
    };
    world
        .agents
        .pane(
            stream,
            &PaneSignal::Evidence {
                evidence: prompt,
                rule: Some(rule.clone()),
            },
        )
        .unwrap();
    let idle = Evidence::Osc7501(
        Stamp {
            seq: 2,
            at: HostTime(200),
        },
        StatusState::Idle,
    );
    let appeared = row(&world.agents, &key);
    assert_eq!(appeared.state.activity(), Activity::NeedsInput);
    assert_eq!(appeared.state.changed_at(), HostTime(100));
    assert_eq!(appeared.state.confirmed_evidence(), Some(prompt));
    world
        .agents
        .pane(
            stream,
            &PaneSignal::Evidence {
                evidence: idle,
                rule: None,
            },
        )
        .unwrap();
    let visible = row(&world.agents, &key);
    assert_eq!(visible.state.activity(), Activity::NeedsInput);
    // OSC Idle also ends the underlying working turn, changing Last result.
    assert_ne!(visible.state.result(), appeared.state.result());
    assert_eq!(visible.state.changed_at(), HostTime(200));
    assert_eq!(visible.state.confirmed_evidence(), Some(prompt));
    assert_eq!(visible.confirmed_rule, Some(rule));
    world
        .agents
        .pane(
            stream,
            &PaneSignal::Evidence {
                evidence: Evidence::Screen(
                    Stamp {
                        seq: 2,
                        at: HostTime(300),
                    },
                    ScreenReport::Idle,
                ),
                rule: None,
            },
        )
        .unwrap();
    let cleared = row(&world.agents, &key);
    assert_eq!(cleared.state.activity(), Activity::Idle);
    assert_eq!(cleared.state.changed_at(), HostTime(300));
    assert_eq!(cleared.state.confirmed_evidence(), Some(idle));
    assert!(cleared.confirmed_rule.is_none());
}

#[tokio::test]
async fn current_question_text_and_time_follow_the_accepted_request() {
    let world = world();
    let web = host("web");
    let key = started(&world, &web, 1);
    let stream = SessionId::new(1);
    let prompt = |text: &str| tauminus_domain::osc_status::AgentQuestion {
        text: text.into(),
        keys: vec![],
    };
    let ask_with = |seq, question| {
        world
            .agents
            .pane(
                stream,
                &PaneSignal::Question {
                    evidence: Evidence::Osc7501(
                        Stamp {
                            seq,
                            at: HostTime(100 + seq),
                        },
                        StatusState::Blocked(None),
                    ),
                    question,
                },
            )
            .unwrap();
    };
    let ask = |seq, text| ask_with(seq, prompt(text));
    ask(1, "First?");
    let first = row(&world.agents, &key).state.prompt_revision();
    ask(2, "First?");
    assert_eq!(row(&world.agents, &key).state.prompt_revision(), first);
    assert_eq!(
        row(&world.agents, &key).question,
        Some((HostTime(101), prompt("First?")))
    );
    ask(3, "Second?");
    assert_ne!(row(&world.agents, &key).state.prompt_revision(), first);
    ask(1, "Old?");
    assert_eq!(
        row(&world.agents, &key).question,
        Some((HostTime(103), prompt("Second?")))
    );
    world.agents.pane(stream, &PaneSignal::Gap).unwrap();
    assert_eq!(row(&world.agents, &key).question, None);
    ask(4, "Second?");
    // Lost output may hide another prompt: no question is offered until the
    // screen is read again.
    assert_eq!(row(&world.agents, &key).question, None);
    world.agents.pane(stream, &PaneSignal::Redrawn).unwrap();
    assert_eq!(
        row(&world.agents, &key).question,
        Some((HostTime(104), prompt("Second?")))
    );
    let revision = row(&world.agents, &key).state.prompt_revision();
    ask_with(
        5,
        tauminus_domain::osc_status::AgentQuestion {
            text: "Second?".into(),
            keys: vec![('a', "Accept".into())],
        },
    );
    let updated = row(&world.agents, &key);
    assert_ne!(updated.state.prompt_revision(), revision);
    assert_eq!(
        updated.question.unwrap().1.keys,
        vec![('a', "Accept".into())]
    );
    reports(&world, 1, 6, StatusState::Working);
    assert_eq!(row(&world.agents, &key).question, None);
}

#[tokio::test]
async fn another_question_on_the_screen_is_a_new_request_unless_the_agent_reported_it() {
    let world = world();
    let web = host("web");
    let key = started(&world, &web, 1);
    let screen = |seq| Evidence::Screen(stamp(seq), ScreenReport::NeedsInput(None));
    let rule = || crate::ports::RuleRef {
        agent: "claude-code".into(),
        version: "1".into(),
        rule: "ask".into(),
        overridden: false,
    };
    let another = |seq| {
        let (evidence, rule) = (screen(seq), rule());
        let signal = PaneSignal::AnotherQuestion { evidence, rule };
        world.agents.pane(SessionId::new(1), &signal).unwrap();
        let row = row(&world.agents, &key);
        (row.request, row.state.prompt_revision())
    };
    evidence(&world, 1, screen(1));
    let first = row(&world.agents, &key);
    let (request, revision) = another(2);
    assert_eq!(request, first.request + 1);
    assert_ne!(revision, first.state.prompt_revision());
    // An old report changes nothing.
    assert_eq!(another(1), (request, revision));

    reports(&world, 1, 3, StatusState::Working);
    reports(&world, 1, 4, StatusState::Blocked(None));
    let told = row(&world.agents, &key).request;
    assert_eq!(another(5).0, told);
}

/// The hook still says Needs input while OSC 7501 moved on (#1181): Send
/// text is refused, with no prompt to confirm, until an OSC 7501 `working`.
#[tokio::test]
async fn a_question_only_the_hook_still_holds_is_refused_with_no_confirmation() {
    let world = world();
    let (id, _events) = open_gate_stream(&world, true);
    started(&world, &HostRef::Local, id.get());
    evidence(
        &world,
        id.get(),
        Evidence::Hook(stamp(1), HookReport::Working),
    );
    evidence(
        &world,
        id.get(),
        Evidence::Hook(
            stamp(2),
            HookReport::NeedsInput(Some(InputKind::Permission)),
        ),
    );
    reports(&world, id.get(), 1, StatusState::Idle);
    for refused in [
        world.agents.gate_user_send(id),
        world.agents.gate_context_send(id),
    ] {
        let refused = refused.unwrap_err();
        assert_eq!(refused.skip.refusal, Refusal::NeedsInput);
        assert!(refused.confirmation.is_none());
    }
    assert!(world.agents.gate_input(id, None).is_err());
    reports(&world, id.get(), 3, StatusState::Working);
    assert!(world.agents.gate_user_send(id).is_ok());
    assert!(world.agents.gate_input(id, None).is_err());
}

/// Dropped OSC 7501 changes mark the state until the next report.
#[tokio::test]
async fn lost_reports_mark_a_gap_until_the_next_report() {
    let world = world();
    let (id, _events) = open_gate_stream(&world, true);
    let key = started(&world, &host("web"), id.get());
    reports(&world, id.get(), 1, StatusState::Working);
    world.agents.pane(id, &PaneSignal::ReportsLost).unwrap();
    let state = row(&world.agents, &key).state;
    assert_eq!(state.stale_source(), Some(Source::Osc7501));
    reports(&world, id.get(), 2, StatusState::Done);
    assert!(!row(&world.agents, &key).state.is_stale());
}

/// Rule 4: a `working` that came after the hook's question releases Send
/// text, though the records showed it already. It publishes no row, starts
/// no turn and counts no result.
#[tokio::test]
async fn a_repeated_working_releases_send_text_and_publishes_no_row() {
    let world = world();
    let (id, _events) = open_gate_stream(&world, true);
    let key = started(&world, &HostRef::Local, id.get());
    reports(&world, id.get(), 1, StatusState::Working);
    evidence(
        &world,
        id.get(),
        Evidence::Hook(
            stamp(1),
            HookReport::NeedsInput(Some(InputKind::Permission)),
        ),
    );
    let refused = world.agents.gate_user_send(id).unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::NeedsInput);
    let before = row(&world.agents, &key).state;
    let mut list = world.agents.subscribe();
    // The rows as they are now.
    assert!(matches!(list.next().await, Some(ListEvent::Rows(_))));
    let still = PaneSignal::StillWorking(Evidence::Osc7501(stamp(2), StatusState::Working));
    world.agents.pane(id, &still).unwrap();
    assert!(world.agents.gate_user_send(id).is_ok());
    let after = row(&world.agents, &key).state;
    assert_eq!(after.activity(), before.activity());
    assert_eq!(after.result_serial(), before.result_serial());
    assert!(
        tokio::time::timeout(Duration::from_millis(50), list.next())
            .await
            .is_err(),
        "a row was published"
    );
}

fn timed(seq: u64, ms: u64) -> Stamp {
    Stamp {
        seq,
        at: HostTime(ms),
    }
}

/// A `working` the pane queued before the hook's question, applied after it,
/// leaves Send text refused (#1181). `signal` is how it comes.
fn an_older_working_opens_nothing(signal: fn(Evidence) -> PaneSignal) {
    let world = world();
    let (id, _events) = open_gate_stream(&world, true);
    started(&world, &HostRef::Local, id.get());
    reports(&world, id.get(), 1, StatusState::Working);
    let asks = HookReport::NeedsInput(Some(InputKind::Permission));
    evidence(&world, id.get(), Evidence::Hook(timed(1, 10), asks));
    let working = |seq, ms| signal(Evidence::Osc7501(timed(seq, ms), StatusState::Working));
    for (seq, ms) in [(2, 9), (3, 10)] {
        world.agents.pane(id, &working(seq, ms)).unwrap();
        for refused in [
            world.agents.gate_user_send(id),
            world.agents.gate_context_send(id),
        ] {
            assert_eq!(refused.unwrap_err().skip.refusal, Refusal::NeedsInput);
        }
    }
    world.agents.pane(id, &working(4, 11)).unwrap();
    assert!(world.agents.gate_user_send(id).is_ok());
}

#[tokio::test]
async fn a_working_from_before_the_hooks_question_leaves_send_text_refused() {
    an_older_working_opens_nothing(|evidence| PaneSignal::Evidence {
        evidence,
        rule: None,
    });
}

#[tokio::test]
async fn a_repeated_working_from_before_the_hooks_question_leaves_send_text_refused() {
    an_older_working_opens_nothing(PaneSignal::StillWorking);
}

/// The hooks of a saved host are stamped by its clock, not this computer's.
#[tokio::test]
async fn a_saved_hosts_hook_question_is_answered_by_its_hooks_only() {
    let world = world();
    let (id, _events) = open_gate_stream(&world, true);
    started(&world, &host("web"), id.get());
    let asks = HookReport::NeedsInput(Some(InputKind::Permission));
    evidence(&world, id.get(), Evidence::Hook(timed(1, 10), asks));
    let working = Evidence::Osc7501(timed(1, 900), StatusState::Working);
    evidence(&world, id.get(), working);
    let refused = world.agents.gate_user_send(id).unwrap_err();
    assert_eq!(refused.skip.refusal, Refusal::NeedsInput);
    evidence(
        &world,
        id.get(),
        Evidence::Hook(timed(2, 11), HookReport::Working),
    );
    assert!(world.agents.gate_user_send(id).is_ok());
}

mod b1206;
mod held_writes;

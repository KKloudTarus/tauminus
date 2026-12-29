// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use tauminus_domain::hold::{
    Attached, Decoder, Frame, Greeting, HeldId, Hello, Nonce, Resume, Role, Secret, Side,
    StartFailure, VERSIONS,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::time::{advance, timeout};

use super::*;
use crate::held::{DialError, Dialled, HeldSession, HolderDial};
use crate::ports::{BeginWrite, BoxFuture, InputDelivery, Repaint, TerminalInput};
use crate::session::SessionError;

const LIMIT: Duration = Duration::from_secs(3);
const PROMPT: &[u8] = b"\r\nPassword: ";

struct Dial(mpsc::UnboundedSender<DuplexStream>);

impl HolderDial for Dial {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
        Box::pin(async {
            let (near, far) = tokio::io::duplex(64 * 1024);
            self.0.send(far).map_err(|_| DialError::Gone)?;
            Ok(Dialled {
                stream: Box::new(near),
                process: 7,
            })
        })
    }

    fn nonce(&self) -> Result<Nonce, DialError> {
        Ok([4; 32])
    }

    fn patience(&self) -> Duration {
        Duration::from_secs(30)
    }

    fn orphan(&self) -> BoxFuture<'_, Result<Option<u32>, String>> {
        Box::pin(std::future::ready(Ok(Some(71))))
    }
}

type Links = mpsc::UnboundedReceiver<DuplexStream>;

fn session() -> HeldSession {
    HeldSession {
        id: HeldId::from_bytes([1; 16]),
        secret: Secret::from_bytes([2; 32]),
        size: None,
        client: [3; 16],
        profile: None,
    }
}

fn waiting() -> (TerminalStream, Links) {
    let (send, links) = mpsc::unbounded_channel();
    let stream = crate::held::attach_later(Arc::new(Dial(send)), session());
    (stream, links)
}

fn attached(resume: Resume) -> Attached {
    Attached {
        resume,
        control: true,
        size: TerminalSize::new(80, 24).unwrap(),
        pid: 1,
        input: 0,
        failure: None,
    }
}

fn picture(start: Attached, offset: u64) -> Vec<Frame> {
    let size = start.size;
    vec![
        Frame::Attached(start),
        Frame::History {
            last: true,
            skipped: 0,
            bytes: b"row\r\n".to_vec(),
        },
        Frame::Snapshot {
            last: true,
            restart: false,
            offset,
            size,
            bytes: b"$ ".to_vec(),
        },
    ]
}

struct Holder {
    wire: DuplexStream,
    frames: Decoder,
}

impl Holder {
    async fn next(&mut self) -> Frame {
        timeout(LIMIT, async {
            loop {
                if let Some(frame) = self.frames.next_frame().unwrap() {
                    return frame;
                }
                let mut buf = [0; 4096];
                let n = self.wire.read(&mut buf).await.unwrap();
                assert_ne!(n, 0, "the link closed");
                self.frames.push(&buf[..n]);
            }
        })
        .await
        .expect("a frame from the app")
    }

    async fn send(&mut self, frames: &[Frame]) {
        let bytes: Vec<_> = frames.iter().flat_map(Frame::encode).collect();
        self.wire.write_all(&bytes).await.unwrap();
    }

    async fn live_prompt(&mut self) {
        self.send(&[Frame::Data {
            offset: 0,
            bytes: PROMPT.to_vec(),
        }])
        .await;
        // ACK means the live prompt reached the stream, before the pump took it.
        loop {
            let Frame::Ack { offset, .. } = self.next().await else {
                panic!("input before the prompt");
            };
            if offset == PROMPT.len() as u64 {
                return;
            }
        }
    }

    async fn accept(links: &mut Links, first: &[Frame]) -> Self {
        let wire = timeout(LIMIT, links.recv()).await.unwrap().unwrap();
        Self::greet(wire, first).await
    }

    async fn greet(wire: DuplexStream, first: &[Frame]) -> Self {
        let mut holder = Self {
            wire,
            frames: Decoder::default(),
        };
        let Frame::Hello(hello) = holder.next().await else {
            panic!("expected a greeting");
        };
        let session = session();
        let greeting = Greeting {
            session: session.id,
            client: hello.nonce,
            holder: [5; 32],
            process: 7,
        };
        let key = session.secret.key(Role::Control);
        let hello = Frame::Hello(Hello {
            versions: VERSIONS,
            features: Vec::new(),
            nonce: greeting.holder,
        });
        let proof = Frame::Proof {
            role: Role::Control,
            mac: key.proof(Side::Holder, Role::Control, &greeting),
        };
        holder.send(&[hello]).await;
        assert!(matches!(holder.next().await, Frame::Proof { .. }));
        holder.send(&[proof]).await;
        assert_eq!(holder.next().await, Frame::InfoRequest);
        assert!(matches!(holder.next().await, Frame::Attach(_)));
        holder.send(first).await;
        holder
    }

    async fn input(&mut self) -> (u64, Vec<u8>) {
        loop {
            match self.next().await {
                Frame::Input { seq, bytes } => return (seq, bytes),
                Frame::Ack { .. } => {}
                other => panic!("unexpected frame {other:?}"),
            }
        }
    }

    // The manual x follows every input the test wants to observe.
    async fn through_x(&mut self) -> Vec<u8> {
        let mut typed = Vec::new();
        loop {
            let (seq, bytes) = self.input().await;
            self.send(&[Frame::InputAck { seq }]).await;
            if bytes == b"x" {
                return typed;
            }
            typed.extend(bytes);
        }
    }
}

async fn take(stream: &mut TerminalStream, expected: TerminalEvent) {
    let event = timeout(LIMIT, stream.events.recv()).await.unwrap();
    assert_eq!(event, Some(expected));
    stream.terminator.taken();
}

async fn connected() -> (TerminalStream, Links, Holder) {
    let (mut stream, mut links) = waiting();
    let start = attached(Resume::Exact);
    let size = start.size;
    let holder = Holder::accept(&mut links, &[Frame::Attached(start)]).await;
    take(&mut stream, TerminalEvent::Resized(size)).await;
    assert!(!stream.terminator.unpainted());
    (stream, links, holder)
}

struct Quiet;

impl OutputSink for Quiet {
    fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }

    fn send_exit(&self, _: Option<u32>) {}
}

// An agent's pump waits for its screen tap. The link can read ahead meanwhile.
fn paused(world: &World, stream: TerminalStream) -> SessionId {
    let slot = world.sessions.reserve().unwrap();
    let meta = SessionMeta {
        agent: true,
        ..SessionMeta::of(SessionKind::Ssh)
    };
    world.sessions.attach(slot, stream, Quiet, meta)
}

async fn queue<T: std::fmt::Debug>(request: impl Future<Output = T>) {
    tokio::select! {
        biased;
        result = request => panic!("answered before handoff: {result:?}"),
        () = std::future::ready(()) => {}
    }
}

#[tokio::test(start_paused = true)]
async fn close_drains_a_full_queue_exactly_once() {
    let world = world();
    let (stream, mut link) = crate::held::testing::held_stream().await;
    let capacity = stream.events.max_capacity();
    let id = paused(&world, stream);
    for fresh in [false, true] {
        link.give(TerminalEvent::Away(true));
        link.give(TerminalEvent::Away(false));
        link.give(TerminalEvent::Repaint(Repaint::Start { fresh }));
        link.give(TerminalEvent::Resized(TerminalSize::new(96, 32).unwrap()));
        link.give(TerminalEvent::Repaint(Repaint::Bytes(b"$ ".to_vec())));
        link.give(TerminalEvent::Repaint(Repaint::End { same: false }));
    }
    for _ in 0..capacity {
        link.give(TerminalEvent::Output(vec![b'a']));
    }
    link.give(TerminalEvent::Closed);
    link.brought();
    let flush = link.flush();
    tokio::pin!(flush);
    queue(&mut flush).await;
    assert!(world.sessions.picture_pending(id).unwrap());
    world.sessions.close(id).unwrap();
    timeout(LIMIT, flush).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn closing_a_full_receiver_counts_only_the_delivered_prefix() {
    let (mut stream, _links, mut holder) = connected().await;
    let mut first = picture(attached(Resume::Fresh), 7);
    first.push(Frame::Data {
        offset: 7,
        bytes: PROMPT.to_vec(),
    });
    first.push(Frame::Resized {
        offset: 7 + PROMPT.len() as u64,
        size: TerminalSize::new(96, 24).unwrap(),
    });
    holder.send(&first).await;
    take(
        &mut stream,
        TerminalEvent::Repaint(Repaint::Start { fresh: true }),
    )
    .await;
    stream.events.close();
    timeout(LIMIT, stream.input.closed()).await.unwrap();
    for paint in [
        Repaint::Rows(b"row\r\n".to_vec()),
        Repaint::Bytes(b"$ ".to_vec()),
        Repaint::End { same: false },
    ] {
        assert!(stream.terminator.unpainted());
        take(&mut stream, TerminalEvent::Repaint(paint)).await;
    }
    // The slot freed by Start may have been reserved just before close.
    if !stream.events.is_empty() {
        assert!(stream.terminator.unpainted());
        take(&mut stream, TerminalEvent::Output(PROMPT.to_vec())).await;
    }
    assert!(!stream.terminator.unpainted());
    assert_eq!(stream.events.recv().await, None);
}

#[tokio::test(start_paused = true)]
async fn reconnects_wait_for_the_last_byte_after_two_pictures() {
    let (mut stream, mut links, mut holder) = connected().await;
    for resume in [Resume::CatchUp, Resume::Fresh] {
        drop(holder);
        take(&mut stream, TerminalEvent::Away(true)).await;
        let mut start = attached(resume);
        let fresh = resume == Resume::Fresh;
        let size = TerminalSize::new(if fresh { 80 } else { 96 }, 24).unwrap();
        start.size = size;
        let first = picture(start, if fresh { 14 } else { 7 });
        holder = Holder::accept(&mut links, &first).await;
        take(&mut stream, TerminalEvent::Away(false)).await;
        assert!(stream.terminator.unpainted());
        for event in [
            TerminalEvent::Repaint(Repaint::Start { fresh }),
            TerminalEvent::Resized(size),
            TerminalEvent::Repaint(Repaint::Rows(b"row\r\n".to_vec())),
            TerminalEvent::Repaint(Repaint::Bytes(b"$ ".to_vec())),
            TerminalEvent::Repaint(Repaint::End { same: false }),
        ] {
            take(&mut stream, event).await;
        }
        assert!(!stream.terminator.unpainted());
    }
    drop(holder);
    take(&mut stream, TerminalEvent::Away(true)).await;
    let (tell, mut decided) = tokio::sync::oneshot::channel();
    let check: BeginWrite = Box::new(move |_| {
        tell.send(()).unwrap();
        false
    });
    let delivery = InputDelivery::reserve_with_completion(
        &Arc::default(),
        Some((check, Box::new(|_| {}))),
        None,
    )
    .unwrap();
    let input = TerminalInput::Text("ho ".into()).with_delivery(Some(delivery));
    stream.input.send(input).await.unwrap();
    let first = [
        Frame::Attached(attached(Resume::Exact)),
        Frame::Data {
            offset: 14,
            bytes: PROMPT.to_vec(),
        },
    ];
    let _holder = Holder::accept(&mut links, &first).await;
    take(&mut stream, TerminalEvent::Away(false)).await;
    assert!(timeout(HANDOFF / 2, &mut decided).await.is_err());
    assert!(stream.terminator.unpainted());
    take(&mut stream, TerminalEvent::Output(PROMPT.to_vec())).await;
    assert!(!stream.terminator.unpainted());
    timeout(HANDOFF / 4, decided).await.unwrap().unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_full_reconnect_cannot_expose_the_old_prompt_to_a_peer() {
    let world = world();
    let (mut stream, mut links, holder) = connected().await;
    drop(holder);
    take(&mut stream, TerminalEvent::Away(true)).await;
    let mut first = vec![Frame::Attached(attached(Resume::Exact))];
    // A holder splits DATA at each resize. Both queues fill before the last frame.
    let mut offset = 0;
    for (cols, chunk) in (81..).zip(PROMPT.chunks(3)) {
        first.push(Frame::Data {
            offset,
            bytes: chunk.to_vec(),
        });
        offset += chunk.len() as u64;
        first.push(Frame::Resized {
            offset,
            size: TerminalSize::new(cols, 24).unwrap(),
        });
    }
    let _holder = Holder::accept(&mut links, &first).await;
    take(&mut stream, TerminalEvent::Away(false)).await;
    let source = paused(&world, stream);
    let (peer, _events, mut input) = gate_stream_with_input(&world, false);
    let guards = vec![guard(source, 0, Some(0))];
    let result = write_after(&world, peer, &mut input, guards, async || {}).await;
    assert_eq!(result, (Err(Refusal::PromptMoved), false));
}

#[tokio::test(start_paused = true)]
async fn failed_attach_and_orphan_leave_one_last_event() {
    let (mut stream, mut links) = waiting();
    take(&mut stream, TerminalEvent::Away(true)).await;
    let mut failed = attached(Resume::Exact);
    failed.failure = Some(StartFailure::NotFound);
    let _holder = Holder::accept(&mut links, &[Frame::Attached(failed)]).await;
    take(&mut stream, TerminalEvent::Lost).await;
    assert_eq!(timeout(LIMIT, stream.events.recv()).await.unwrap(), None);

    let (mut stream, links, holder) = connected().await;
    drop(links);
    drop(holder);
    let words = crate::held::orphan_words(Some(71));
    let bytes = format!("\x1b[0m\r\n{words}\r\n").into_bytes();
    for paint in [
        Repaint::Start { fresh: false },
        Repaint::Bytes(bytes),
        Repaint::End { same: false },
    ] {
        take(&mut stream, TerminalEvent::Repaint(paint)).await;
    }
    take(&mut stream, TerminalEvent::Lost).await;
    assert!(!stream.terminator.unpainted());
    assert!(stream.events.try_recv().is_err());
}

#[tokio::test(start_paused = true)]
async fn a_cancel_expires_behind_an_unanswered_question() {
    for blocking in [false, true] {
        for delay in [HANDOFF, HANDOFF + Duration::from_millis(1)] {
            let world = world();
            let (id, _events, mut input) = gate_stream_with_input(&world, true);
            let key = started(&world, &HostRef::Local, id.get());
            let revision = streams::offer_smart_question(&world, &key, id, 1, "Yes");
            let answer = world.agents.answer_question(key.clone(), id, revision, 'y');
            let cancel = world.agents.cancel(&key);
            tokio::pin!(answer, cancel);
            queue(&mut answer).await;
            queue(&mut cancel).await;
            advance(delay).await;
            let first = input.try_recv().unwrap();
            let second = input.try_recv().unwrap();
            let (text, _) = second.clone().split_delivery();
            assert_eq!(text, TerminalInput::Text("\x1b".into()));
            drop(first);
            assert!(answer.await.is_err());
            let typed = decide(second, blocking);
            assert_eq!(typed, delay == HANDOFF);
            assert_eq!(cancel.await.is_ok(), typed);
            assert!(input.try_recv().is_err());
            world.sessions.take_control(id).unwrap();
        }
    }
}

#[tokio::test(start_paused = true)]
async fn two_cancels_behind_one_answer_send_only_one_escape() {
    let world = world();
    let (id, _events, mut input) = gate_stream_with_input(&world, true);
    let key = started(&world, &HostRef::Local, id.get());
    let revision = streams::offer_smart_question(&world, &key, id, 1, "Yes");
    let answer = world.agents.answer_question(key.clone(), id, revision, 'y');
    let first = world.agents.cancel(&key);
    let second = world.agents.cancel(&key);
    tokio::pin!(answer, first, second);
    queue(&mut answer).await;
    queue(&mut first).await;
    let early = tokio::select! {
        biased;
        result = &mut second => Some(result),
        () = std::future::ready(()) => None,
    };
    let mut typed = Vec::new();
    while let Ok(message) = input.try_recv() {
        if let Some((TerminalInput::Text(text), _)) = message.at_writer() {
            typed.push(text);
        }
    }
    answer.await.unwrap();
    first.await.unwrap();
    let repeated = match early {
        Some(result) => result,
        None => second.await,
    };
    assert_eq!(typed, ["y", "\x1b"], "second cancel: {repeated:?}");
    world.sessions.take_control(id).unwrap();
}

#[tokio::test(start_paused = true)]
async fn a_failed_answer_keeps_only_the_desktop_cancel() {
    for blocking in [false, true] {
        let world = world();
        let (id, _events, mut input) = gate_stream_with_input(&world, true);
        let key = started(&world, &HostRef::Local, id.get());
        let revision = streams::offer_smart_question(&world, &key, id, 1, "Yes");
        let offer = offered(&world, id);
        let answer = world.agents.answer_question(key.clone(), id, revision, 'y');
        let cancel = world.agents.cancel(&key);
        tokio::pin!(answer, cancel);
        queue(&mut answer).await;
        queue(&mut cancel).await;
        let write = world
            .agents
            .write_input(id, "other".into(), Some(&offer), Vec::new());
        let refused = timeout(HANDOFF, write).await.unwrap().unwrap().unwrap_err();
        assert_eq!(refused.skip.refusal, Refusal::Busy);
        let (_, delivery) = input.try_recv().unwrap().split_delivery();
        let delivery = delivery.unwrap();
        delivery.failed();
        drop(delivery);
        assert!(answer.await.is_err());
        assert!(matches!(
            world.sessions.take_control(id),
            Err(SessionError::ControlBusy)
        ));
        let message = input.try_recv().unwrap();
        let (text, _) = message.clone().split_delivery();
        assert_eq!(text, TerminalInput::Text("\x1b".into()));
        assert!(decide(message, blocking));
        cancel.await.unwrap();
        let _peer = world.sessions.take_control(id).unwrap();
        assert!(world.agents.cancel(&key).await.is_err());
        assert!(input.try_recv().is_err());
    }
}

#[tokio::test(start_paused = true)]
async fn a_link_lost_while_both_keys_wait_sends_neither_on_return() {
    let world = world();
    let (stream, mut links, mut holder) = connected().await;
    holder.live_prompt().await;
    let id = paused(&world, stream);
    let key = started(&world, &HostRef::Local, id.get());
    let revision = streams::offer_smart_question(&world, &key, id, 1, "Yes");
    let answer = world.agents.answer_question(key.clone(), id, revision, 'y');
    let cancel = world.agents.cancel(&key);
    tokio::pin!(answer, cancel);
    queue(&mut answer).await;
    queue(&mut cancel).await;
    assert!(timeout(HANDOFF / 2, holder.input()).await.is_err());
    drop(holder);
    let wire = timeout(HANDOFF / 4, links.recv()).await.unwrap().unwrap();
    advance(HANDOFF).await;
    assert!(answer.await.is_err());
    assert!(cancel.await.is_err());
    let back = Frame::Attached(attached(Resume::Exact));
    let mut holder = Holder::greet(wire, &[back]).await;
    world.sessions.write_text(id, "x".into()).await.unwrap();
    assert_eq!(holder.through_x().await, [] as [u8; 0]);
}

#[tokio::test(start_paused = true)]
async fn a_broken_link_cannot_replay_a_refused_cancel() {
    let world = world();
    let (stream, mut links, mut holder) = connected().await;
    let id = paused(&world, stream);
    let key = started(&world, &HostRef::Local, id.get());
    let revision = streams::offer_smart_question(&world, &key, id, 1, "Yes");
    let answer = world.agents.answer_question(key.clone(), id, revision, 'y');
    let cancel = world.agents.cancel(&key);
    tokio::pin!(answer, cancel);
    queue(&mut answer).await;
    queue(&mut cancel).await;
    let (seq, bytes) = holder.input().await;
    assert_eq!(bytes, b"y");
    holder.send(&[Frame::InputAck { seq }]).await;
    answer.await.unwrap();
    // Lose the rest of the wire. The holder only accepted the answer.
    drop(holder);
    let result = timeout(LIMIT, cancel).await.unwrap();
    let mut back = attached(Resume::Exact);
    back.input = seq;
    let mut holder = Holder::accept(&mut links, &[Frame::Attached(back)]).await;
    world.sessions.write_text(id, "x".into()).await.unwrap();
    let typed = holder.through_x().await;
    if result.is_err() {
        assert!(typed.is_empty(), "replayed after refusal: {typed:?}");
    } else {
        assert_eq!(typed, b"\x1b");
    }
}

#[tokio::test(start_paused = true)]
async fn a_cancel_that_timed_out_on_a_dead_link_lets_the_next_cancel_start() {
    let world = world();
    let (stream, mut link) = crate::held::testing::held_stream().await;
    let id = paused(&world, stream);
    let key = started(&world, &HostRef::Local, id.get());
    let first = world.agents.cancel(&key);
    tokio::pin!(first);
    queue(&mut first).await;
    let expired = timeout(LIMIT, link.input()).await.unwrap();
    advance(HANDOFF).await;
    assert!(matches!(
        first.await,
        Err(AgentError::Runtime(AgentRuntimeError::Unavailable(why))) if why.contains("busy")
    ));

    // The link still holds the first delivery when the user retries.
    let second = world.agents.cancel(&key);
    tokio::pin!(second);
    queue(&mut second).await;
    assert!(expired.at_writer().is_none());
    let retry = timeout(LIMIT, link.input()).await.unwrap();
    let (typed, _) = retry.at_writer().unwrap();
    assert_eq!(typed, TerminalInput::Text("\x1b".into()));
    second.await.unwrap();
    world.sessions.take_control(id).unwrap();
}

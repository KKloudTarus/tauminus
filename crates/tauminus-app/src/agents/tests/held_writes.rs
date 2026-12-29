// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Guarded writes through a holder's link, with a scripted holder.

use std::sync::Mutex;
use std::sync::atomic::AtomicU32;

use tauminus_domain::TerminalSize;
use tauminus_domain::hold::{
    Attached, Decoder, Frame, Greeting, HeldId, Hello, Resume, Role, Secret, Side, VERSIONS,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::sync::Notify;

use super::*;
use crate::held::{DialError, Dialled, HeldSession, HolderDial};
use crate::ports::BoxFuture;

const ID: [u8; 16] = [1; 16];
const SECRET: [u8; 32] = [2; 32];

#[derive(Default)]
struct Script {
    dials: AtomicU32,
    /// The current link breaks.
    cut: Notify,
    /// The next dial gets through.
    open: Notify,
    /// What the holder's program was given.
    typed: Mutex<Vec<u8>>,
    /// What the next link sends, `ATTACHED` first, in one piece.
    back: Mutex<Vec<Frame>>,
}

struct Scripted(Arc<Script>);

async fn next(stream: &mut DuplexStream, frames: &mut Decoder) -> Option<Frame> {
    loop {
        if let Some(frame) = frames.next_frame().ok()? {
            return Some(frame);
        }
        let mut bytes = [0; 4096];
        let n = stream.read(&mut bytes).await.ok().filter(|&n| n > 0)?;
        frames.push(&bytes[..n]);
    }
}

fn attached(resume: Resume) -> Frame {
    Frame::Attached(Attached {
        resume,
        control: true,
        size: TerminalSize::new(80, 24).unwrap(),
        pid: 1,
        input: 0,
        failure: None,
    })
}

async fn holder(mut stream: DuplexStream, n: u32, script: Arc<Script>) {
    let mut frames = Decoder::default();
    let Some(Frame::Hello(hello)) = next(&mut stream, &mut frames).await else {
        return;
    };
    let ours = [5; 32];
    let greeting = Greeting {
        session: HeldId::from_bytes(ID),
        client: hello.nonce,
        holder: ours,
        process: 7,
    };
    let key = Secret::from_bytes(SECRET).key(Role::Control);
    let hello = Frame::Hello(Hello {
        versions: VERSIONS,
        features: Vec::new(),
        nonce: ours,
    });
    stream.write_all(&hello.encode()).await.unwrap();
    let Some(Frame::Proof { .. }) = next(&mut stream, &mut frames).await else {
        return;
    };
    let proof = Frame::Proof {
        role: Role::Control,
        mac: key.proof(Side::Holder, Role::Control, &greeting),
    };
    stream.write_all(&proof.encode()).await.unwrap();
    loop {
        match next(&mut stream, &mut frames).await {
            Some(Frame::Attach(_)) => break,
            Some(_) => {}
            None => return,
        }
    }
    let out = if n == 1 {
        let shown = Frame::Data {
            offset: 0,
            bytes: b"$ ec".to_vec(),
        };
        vec![attached(Resume::Exact), shown]
    } else {
        std::mem::take(&mut *script.back.lock().unwrap())
    };
    let bytes: Vec<u8> = out.iter().flat_map(Frame::encode).collect();
    stream.write_all(&bytes).await.unwrap();
    loop {
        let frame = tokio::select! {
            () = script.cut.notified() => return,
            frame = next(&mut stream, &mut frames) => frame,
        };
        match frame {
            Some(Frame::Input { seq, bytes }) => {
                script.typed.lock().unwrap().extend(bytes);
                let ack = Frame::InputAck { seq };
                if stream.write_all(&ack.encode()).await.is_err() {
                    return;
                }
            }
            Some(_) => {}
            None => return,
        }
    }
}

impl HolderDial for Scripted {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
        Box::pin(async move {
            let n = self.0.dials.fetch_add(1, Ordering::SeqCst) + 1;
            if n > 1 {
                self.0.open.notified().await;
            }
            let (ours, theirs) = tokio::io::duplex(64 * 1024);
            tokio::spawn(holder(theirs, n, Arc::clone(&self.0)));
            Ok(Dialled {
                stream: Box::new(ours),
                process: 7,
            })
        })
    }

    fn patience(&self) -> Duration {
        Duration::from_secs(30)
    }

    fn nonce(&self) -> Result<tauminus_domain::hold::Nonce, DialError> {
        Ok([4; 32])
    }
}

struct Quiet;
impl OutputSink for Quiet {
    fn send_output(&self, _: u64, _batch: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }
    fn send_exit(&self, _code: Option<u32>) {}
}

/// What the link that comes back sends right behind `ATTACHED`: output of
/// `shown`, or a picture of it.
fn coming_back(resume: Resume, shown: &[u8]) -> Vec<Frame> {
    let size = TerminalSize::new(80, 24).unwrap();
    let screen = [&b"\x1b[H\x1b[2J$ ec"[..], shown].concat();
    let end = 4 + shown.len() as u64;
    let picture = || {
        vec![
            Frame::History {
                last: true,
                skipped: 0,
                bytes: Vec::new(),
            },
            Frame::Snapshot {
                last: true,
                restart: false,
                offset: end,
                size,
                bytes: screen.clone(),
            },
        ]
    };
    let rest = match resume {
        Resume::Exact if shown.is_empty() => Vec::new(),
        Resume::Exact => vec![Frame::Data {
            offset: 4,
            bytes: shown.to_vec(),
        }],
        _ => picture(),
    };
    [vec![attached(resume)], rest].concat()
}

/// `ho ` is queued at `$ ec` of a kept terminal whose link is broken. The
/// link comes back with a password prompt or a new prompt already behind
/// `ATTACHED`: the write is decided on that and refused, and nothing of it
/// reaches the program. With nothing new it goes out (#1181).
#[tokio::test]
async fn a_write_queued_while_away_is_decided_on_the_output_that_came_back() {
    let cases = [Resume::Exact, Resume::CatchUp, Resume::Fresh]
        .into_iter()
        .flat_map(|resume| [&b"\r\nPassword: "[..], b"\r\nnew$ "].map(|prompt| (resume, prompt)));
    for (resume, prompt) in cases.chain([(Resume::Exact, &b""[..])]) {
        {
            let case = format!("{resume:?} {:?}", String::from_utf8_lossy(prompt));
            let world = world();
            let script = Arc::new(Script::default());
            *script.back.lock().unwrap() = coming_back(resume, prompt);
            let id = held_by(&world, &script, SessionMeta::of(SessionKind::Ssh)).await;

            shown(&world, id, b"$ ec").await;
            let seen = world.sessions.received(id).unwrap();
            script.cut.notify_waiters();
            tokio::time::timeout(Duration::from_secs(5), async {
                while script.dials.load(Ordering::SeqCst) < 2 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the app dials again");
            let writing =
                world
                    .agents
                    .write_input(id, "ho ".into(), None, vec![guard(id, 0, Some(seen))]);
            tokio::pin!(writing);
            // In the link's queue before it is back.
            tokio::select! {
                biased;
                result = &mut writing => panic!("{case}: answered while away: {result:?}"),
                () = std::future::ready(()) => {}
            }
            script.open.notify_one();
            let result = tokio::time::timeout(Duration::from_secs(10), writing)
                .await
                .expect("the write is answered")
                .unwrap()
                .map_err(|refused| refused.skip.refusal);
            let out = prompt.is_empty();
            assert_eq!(result.is_ok(), out, "{case}: {result:?}");
            // What is typed later comes after anything of the write.
            world.sessions.write_text(id, "x".into()).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), async {
                while !script.typed.lock().unwrap().ends_with(b"x") {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the program gets what is typed");
            let typed = if out { &b"ho x"[..] } else { b"x" };
            assert_eq!(*script.typed.lock().unwrap(), typed, "{case}");
        }
    }
}

async fn scripted_stream(script: &Arc<Script>) -> TerminalStream {
    let dial: Arc<dyn HolderDial> = Arc::new(Scripted(Arc::clone(script)));
    let session = HeldSession {
        id: HeldId::from_bytes(ID),
        secret: Secret::from_bytes(SECRET),
        size: None,
        client: [3; 16],
        profile: None,
    };
    crate::held::attach(dial, session).await.unwrap().stream
}

#[tokio::test(start_paused = true)]
async fn a_write_after_two_absences_waits_for_the_last_output() {
    use crate::ports::{BeginWrite, InputDelivery, TerminalInput};
    let script = Arc::new(Script::default());
    let mut stream = scripted_stream(&script).await;
    let mut take = async |expected| {
        let event = tokio::time::timeout(Duration::from_secs(2), stream.events.recv())
            .await
            .expect("an event");
        assert_eq!(event, Some(expected));
        stream.terminator.taken();
    };
    take(TerminalEvent::Output(b"$ ec".to_vec())).await;
    for prompt in [&b""[..], b"\r\nPassword: "] {
        script.cut.notify_one();
        take(TerminalEvent::Away(true)).await;
        *script.back.lock().unwrap() = coming_back(Resume::Exact, prompt);
        script.open.notify_one();
        take(TerminalEvent::Away(false)).await;
    }
    let output = tokio::time::timeout(Duration::from_secs(2), stream.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output, TerminalEvent::Output(b"\r\nPassword: ".to_vec()));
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
    let write = TerminalInput::Text("ho ".into()).with_delivery(Some(delivery));
    stream.input.send(write).await.unwrap();
    let early = tokio::time::timeout(HANDOFF / 2, &mut decided).await;
    assert!(early.is_err(), "decided before the session took the prompt");
    assert!(stream.terminator.unpainted());
    stream.terminator.taken();
    assert!(!stream.terminator.unpainted());
    tokio::time::timeout(HANDOFF / 4, decided)
        .await
        .unwrap()
        .unwrap();
}

#[tokio::test(start_paused = true)]
async fn the_session_counts_the_last_event_too() {
    for end in [
        TerminalEvent::Exited {
            code: Some(0),
            signal: None,
        },
        TerminalEvent::Lost,
        TerminalEvent::Closed,
    ] {
        let world = world();
        let (_, mut pane) = Pane::held(&world).await;
        pane.link().give(end);
        pane.link().flush().await;
    }
}

/// A kept session that `script` holds, shown with `meta`.
async fn held_by(world: &World, script: &Arc<Script>, meta: SessionMeta) -> SessionId {
    let stream = scripted_stream(script).await;
    world
        .sessions
        .attach(world.sessions.reserve().unwrap(), stream, Quiet, meta)
}

/// Esc asked for to stop an agent goes at once, also while the session takes
/// none of the output the link has.
#[tokio::test]
async fn a_cancel_goes_at_once_while_the_session_takes_no_output() {
    let world = world();
    let script = Arc::new(Script::default());
    // An agent's session takes no output until its screen model is in.
    let meta = SessionMeta {
        agent: true,
        ..SessionMeta::of(SessionKind::Ssh)
    };
    let id = held_by(&world, &script, meta).await;
    let key = start(&world, &HostRef::Local);
    world.agents.attach(&key, id).unwrap();
    reports(&world, id.get(), 1, StatusState::Working);
    world.agents.cancel(&key).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while script.typed.lock().unwrap().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the program gets the key");
    assert_eq!(*script.typed.lock().unwrap(), b"\x1b");
}

#[tokio::test(start_paused = true)]
async fn a_cancel_behind_a_held_answer_waits_at_most_one_handoff() {
    let world = world();
    let script = Arc::new(Script::default());
    let meta = SessionMeta {
        agent: true,
        ..SessionMeta::of(SessionKind::Ssh)
    };
    let id = held_by(&world, &script, meta).await;
    let key = started(&world, &HostRef::Local, id.get());
    let revision = streams::offer_smart_question(&world, &key, id, 1, "Yes");
    let answer = world.agents.answer_question(key.clone(), id, revision, 'y');
    tokio::pin!(answer);
    tokio::select! {
        biased;
        result = &mut answer => panic!("answer before handoff: {result:?}"),
        () = std::future::ready(()) => {}
    }
    tokio::time::advance(HANDOFF / 4).await;
    let asked = Instant::now();
    world.agents.cancel(&key).await.unwrap();
    assert!((HANDOFF * 3 / 4..HANDOFF).contains(&asked.elapsed()));
    assert!(answer.await.is_err());
    assert_eq!(*script.typed.lock().unwrap(), b"\x1b");
}

/// A pane whose link the test plays, or a plain stream.
enum Pane {
    Held(Box<crate::held::testing::HeldLink>),
    Plain(
        mpsc::Sender<TerminalEvent>,
        mpsc::Receiver<crate::ports::TerminalInput>,
    ),
}

impl Pane {
    async fn held(world: &World) -> (SessionId, Self) {
        let (stream, link) = crate::held::testing::held_stream().await;
        let meta = SessionMeta::of(SessionKind::Ssh);
        let slot = world.sessions.reserve().unwrap();
        (
            world.sessions.attach(slot, stream, Quiet, meta),
            Self::Held(Box::new(link)),
        )
    }

    fn plain(world: &World) -> (SessionId, Self) {
        let (id, events, input) = gate_stream_with_input(world, false);
        (id, Self::Plain(events, input))
    }

    fn link(&mut self) -> &mut crate::held::testing::HeldLink {
        match self {
            Self::Held(link) => link,
            Self::Plain(..) => panic!("a plain stream has no link"),
        }
    }

    async fn show(&mut self, world: &World, id: SessionId, bytes: &[u8]) {
        let event = TerminalEvent::Output(bytes.to_vec());
        match self {
            Self::Held(link) => {
                link.give(event);
                link.flush().await;
            }
            Self::Plain(events, _) => events.send(event).await.unwrap(),
        }
        shown(world, id, bytes).await;
    }

    async fn input(&mut self) -> crate::ports::TerminalInput {
        match self {
            Self::Held(link) => link.input().await,
            Self::Plain(_, input) => input.recv().await.unwrap(),
        }
    }
}

/// `ho ` written to `target` on what `guards` saw, let out at the writer of
/// `pane` or not.
async fn write_to(
    world: &World,
    target: SessionId,
    guards: &[InputGuard],
    pane: &mut Pane,
    blocking: bool,
) -> (Result<(), Refusal>, bool) {
    let writing = world
        .agents
        .write_input(target, "ho ".into(), None, guards.to_vec());
    tokio::pin!(writing);
    let message = tokio::select! {
        biased;
        // Refused before the handoff, as on live output that moved on.
        result = &mut writing => {
            return (result.unwrap().map_err(|refused| refused.skip.refusal), false);
        }
        message = pane.input() => message,
    };
    let sent = decide(message, blocking);
    let result = writing
        .await
        .unwrap()
        .map_err(|refused| refused.skip.refusal);
    (result, sent)
}

/// A picture that the link of the target, of the source or of a peer has and
/// the session has not taken, then one it paints, refuses a write at both
/// kinds of writer, also to a plain stream. The same prompt after its end lets
/// it out.
#[tokio::test]
async fn a_picture_on_its_way_to_the_session_refuses_a_write_until_it_is_painted() {
    use crate::ports::Repaint;
    let cases = [
        (true, true, true),
        (false, true, true),
        (false, false, true),
        (false, true, false),
    ];
    for (on_source, pictured_on_source, held_peer) in cases {
        for blocking in [false, true] {
            let world = world();
            let (source, mut at_source) = Pane::held(&world).await;
            let (peer, mut at_peer) = if held_peer {
                Pane::held(&world).await
            } else {
                Pane::plain(&world)
            };
            at_source.show(&world, source, b"$ ec").await;
            let seen = world.sessions.received(source).unwrap();
            let guards = [guard(source, 0, Some(seen))];
            let case = format!(
                "to the source {on_source}, at the source {pictured_on_source}, \
                 held peer {held_peer}, blocking {blocking}"
            );
            let target = if on_source { source } else { peer };
            let screen = if pictured_on_source {
                &b"$ ec"[..]
            } else {
                b""
            };
            let paints = [
                // Two, the first cut off by the second.
                vec![
                    Repaint::Start { fresh: true },
                    Repaint::Start { fresh: true },
                ],
                vec![Repaint::Bytes(screen.to_vec())],
                vec![Repaint::End { same: true }],
            ];
            for (step, paint) in paints.into_iter().enumerate() {
                let pictured = if pictured_on_source {
                    &mut at_source
                } else {
                    &mut at_peer
                };
                for paint in paint {
                    pictured.link().give(TerminalEvent::Repaint(paint));
                }
                // The first step stays on its way.
                if step > 0 {
                    pictured.link().flush().await;
                }
                let pane = if on_source {
                    &mut at_source
                } else {
                    &mut at_peer
                };
                let decided = write_to(&world, target, &guards, pane, blocking).await;
                let expected = if step == 2 {
                    (Ok(()), true)
                } else {
                    (Err(Refusal::PromptMoved), false)
                };
                assert_eq!(decided, expected, "{case}, step {step}");
            }
        }
    }
}

/// The source's link came back where it was, with the echo of the suffix or
/// a password prompt that the session has not taken: a write to the peer is
/// refused until it is taken, then decided as on live output.
#[tokio::test]
async fn what_the_sources_new_link_brought_first_is_taken_before_a_write_to_a_peer() {
    for (brought, goes_out) in [(&b"ho"[..], true), (b"\r\nPassword: ", false)] {
        for blocking in [false, true] {
            let world = world();
            let (source, mut at_source) = Pane::held(&world).await;
            let (peer, mut at_peer) = Pane::plain(&world);
            at_source.show(&world, source, b"$ ec").await;
            let seen = world.sessions.received(source).unwrap();
            let guards = [guard(source, 0, Some(seen))];
            let case = format!(
                "{:?}, blocking {blocking}",
                String::from_utf8_lossy(brought)
            );
            at_source
                .link()
                .give(TerminalEvent::Output(brought.to_vec()));
            at_source.link().brought();
            let before = write_to(&world, peer, &guards, &mut at_peer, blocking).await;
            assert_eq!(before, (Err(Refusal::PromptMoved), false), "{case}");
            at_source.link().flush().await;
            let (result, sent) = write_to(&world, peer, &guards, &mut at_peer, blocking).await;
            assert_eq!(
                (result.is_ok(), sent),
                (goes_out, goes_out),
                "{case}: {result:?}"
            );
        }
    }
}

/// In a broadcast the source's own echo is nearly always on its way: a write
/// to the peer goes out.
#[tokio::test]
async fn a_broadcast_goes_out_while_the_sources_echo_is_on_its_way() {
    for blocking in [false, true] {
        let world = world();
        let (source, mut at_source) = Pane::held(&world).await;
        let (peer, mut at_peer) = Pane::plain(&world);
        at_source.show(&world, source, b"$ ec").await;
        let seen = world.sessions.received(source).unwrap();
        let guards = [guard(source, 0, Some(seen))];
        at_source.link().give(TerminalEvent::Output(b"ho".to_vec()));
        let decided = write_to(&world, peer, &guards, &mut at_peer, blocking).await;
        assert_eq!(decided, (Ok(()), true), "blocking {blocking}");
    }
}

/// An agent that animates while it asks: its question is answered while its
/// output is on its way, and not while a picture is.
#[tokio::test]
async fn a_question_is_answered_while_output_pours_in() {
    use crate::ports::{PaneSignal, Repaint};
    use tauminus_domain::osc_status::AgentQuestion;
    for blocking in [false, true] {
        let world = world();
        let (session, mut pane) = Pane::held(&world).await;
        let key = start(&world, &HostRef::Local);
        world.agents.attach(&key, session).unwrap();
        let ask = |seq| {
            let state = StatusState::Blocked(Some(InputKind::Question));
            let question = AgentQuestion {
                text: "Choose".into(),
                keys: vec![('y', "Yes".to_owned())],
            };
            let signal = PaneSignal::Question {
                evidence: Evidence::Osc7501(stamp(seq), state),
                question,
            };
            world.agents.pane(session, &signal).unwrap();
            row(&world.agents, &key).state.prompt_revision()
        };
        let answer = async |revision, pane: &mut Pane| {
            let answering = world
                .agents
                .answer_question(key.clone(), session, revision, 'y');
            tokio::pin!(answering);
            let message = tokio::select! {
                biased;
                result = &mut answering => panic!("returned before handoff: {result:?}"),
                message = pane.input() => message,
            };
            let sent = decide(message, blocking);
            (answering.await.is_ok(), sent)
        };
        let first = ask(1);
        for frame in [&b"\r\x1b[2K|"[..], b"\r\x1b[2K/"] {
            pane.link().give(TerminalEvent::Output(frame.to_vec()));
        }
        let answered = answer(first, &mut pane).await;
        assert_eq!(answered, (true, true), "output, blocking {blocking}");
        let second = ask(2);
        let start = Repaint::Start { fresh: true };
        pane.link().give(TerminalEvent::Repaint(start));
        let answered = answer(second, &mut pane).await;
        assert_eq!(answered, (false, false), "a picture, blocking {blocking}");
    }
}

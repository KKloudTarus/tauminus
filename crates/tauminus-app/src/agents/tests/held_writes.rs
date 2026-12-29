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
    /// The first link breaks.
    cut: Notify,
    /// The second dial gets through.
    open: Notify,
    /// What the holder's program was given.
    typed: Mutex<Vec<u8>>,
    /// What the second link sends, `ATTACHED` first, in one piece.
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
            () = script.cut.notified(), if n == 1 => return,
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
            let dial: Arc<dyn HolderDial> = Arc::new(Scripted(Arc::clone(&script)));
            let session = HeldSession {
                id: HeldId::from_bytes(ID),
                secret: Secret::from_bytes(SECRET),
                size: None,
                client: [3; 16],
                profile: None,
            };
            let held = crate::held::attach(dial, session).await.unwrap();
            let id = world.sessions.attach(
                world.sessions.reserve().unwrap(),
                held.stream,
                Quiet,
                SessionMeta::of(SessionKind::Ssh),
            );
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

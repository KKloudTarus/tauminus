// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The app's side of a held session (ADR 0053): it proves the session's
//! secret, attaches, and turns the holder's frames into a [`TerminalStream`].
//! A connection that breaks is made again where it stopped, so the session
//! above sees one stream until the program ends or the holder is gone.
//!
//! Dropping the stream leaves the program running. Only its
//! [`Terminator`] ends it.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tauminus_domain::TerminalSize;
use tauminus_domain::hold::{
    Attach, Attached, Decoder, Details, Exit, Frame, FrameError, Greeting, HeldId, Hello,
    INPUT_QUEUE, MAX_CHUNK, Nonce, Profile, Resume, Rgb, Role, Secret, Side, StartFailure,
    VERSIONS, WINDOW,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, timeout};
use tracing::{debug, warn};

use crate::ports::{
    BoxFuture, Foreground, InputDelivery, Repaint, TerminalEvent, TerminalInput, TerminalStream,
    Terminator,
};

/// How long a holder may take to answer a new connection.
const GREETING: Duration = Duration::from_secs(10);
/// Tries again after this, twice as long each time up to [`SLOWEST`].
const FIRST_WAIT: Duration = Duration::from_millis(50);
const SLOWEST: Duration = Duration::from_secs(2);
/// Output given to the session and not taken by it yet, in events.
const EVENTS: usize = 4;
/// Events waiting for a place among those. The socket is not read past it.
const WAITING: usize = 4;
/// Input messages waiting to be sent.
const INPUTS: usize = 64;
/// Input the holder has not written to the program yet. Below what it keeps,
/// so a connection made again can send all of it once more.
const UNWRITTEN: usize = INPUT_QUEUE / 2;

/// The colours a program may ask its terminal for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Looks {
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    pub cursor: Option<Rgb>,
    pub palette: Vec<Rgb>,
}

/// A connection to a holder, however it is reached.
pub trait Duplex: AsyncRead + AsyncWrite + Send + Unpin + 'static {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin + 'static> Duplex for T {}

/// Why a holder could not be reached.
#[derive(Debug, thiserror::Error)]
pub enum DialError {
    /// There is no holder any more. Trying again is useless.
    #[error("the session is no longer kept")]
    Gone,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// A new connection, and the process at its other end as the system tells it:
/// 0 when that is another machine.
pub struct Dialled {
    pub stream: Box<dyn Duplex>,
    pub process: u32,
}

impl std::fmt::Debug for Dialled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dialled")
            .field("process", &self.process)
            .finish_non_exhaustive()
    }
}

/// Reaches one holder: its socket on this machine, or a channel to a host.
pub trait HolderDial: Send + Sync + 'static {
    fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>>;

    /// How long to keep trying after a connection broke.
    fn patience(&self) -> Duration;

    /// Bytes nobody can guess, new at every call. This crate has no source
    /// of its own.
    fn nonce(&self) -> Result<Nonce, DialError>;

    /// Clears what a holder that is gone left behind. Called once, after the
    /// session has recorded that it was lost.
    fn clear(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// What runs in front of the program `pid`, where that can be read.
    fn foreground(&self, _pid: u32) -> Foreground {
        Foreground::Idle
    }
}

/// What the app knows of a session it attaches to.
#[derive(Debug, Clone)]
pub struct HeldSession {
    pub id: HeldId,
    pub secret: Secret,
    /// `None` until a window says one.
    pub size: Option<TerminalSize>,
    /// Random, one for each run of the app.
    pub client: [u8; 16],
    /// What the app's terminals say of themselves, `None` while that is not
    /// known: the holder then goes on with what it was told before. A change
    /// reaches it at once.
    pub profile: Option<watch::Receiver<Option<Profile>>>,
}

#[derive(Debug, thiserror::Error)]
pub enum HeldError {
    #[error(transparent)]
    Dial(#[from] DialError),
    /// The holder does not know the secret, or is another program.
    #[error("the kept session refused this app")]
    Refused,
    /// It speaks only versions this app does not.
    #[error("the kept session was started by an incompatible version of Tauminus")]
    Version,
    #[error("the kept session did not answer")]
    Silent,
    /// The program did not start, and nothing is kept.
    #[error("the program could not be started")]
    Start(StartFailure),
}

/// A session the app has control of.
pub struct HeldTerminal {
    pub stream: TerminalStream,
    /// What the app that started it wrote into its launch.
    pub note: Vec<u8>,
    /// The size its screen has now.
    pub size: TerminalSize,
}

impl std::fmt::Debug for HeldTerminal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HeldTerminal")
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}

/// Attaches to a holder and takes control. The first attach also starts the
/// program, and this returns once it runs.
///
/// # Errors
/// When the holder cannot be reached, does not accept the secret, or could
/// not start the program. Nothing is tried twice.
pub async fn attach(
    dial: Arc<dyn HolderDial>,
    session: HeldSession,
) -> Result<HeldTerminal, HeldError> {
    let mut link = timeout(GREETING, Link::open(&*dial, &session))
        .await
        .map_err(|_| HeldError::Silent)??;
    link.queue(&Frame::Attach(session.ask(session.size, None)));
    let attached = timeout(GREETING, link.attached())
        .await
        .map_err(|_| HeldError::Silent)??;
    if let Some(failure) = attached.failure {
        return Err(HeldError::Start(failure));
    }
    let details = link.details.as_mut();
    let note = details.map_or_else(Vec::new, |details| std::mem::take(&mut details.note));
    let (events, received) = mpsc::channel(EVENTS);
    let (input, inputs) = mpsc::channel(INPUTS);
    let (end, ending) = watch::channel(false);
    let (program, pid) = watch::channel(attached.pid);
    let mut driver = Driver {
        size: session.size,
        shown: attached.size,
        session,
        dial: Arc::clone(&dial),
        link,
        events,
        waiting: VecDeque::new(),
        inputs: Some(inputs),
        unwritten: VecDeque::new(),
        unwritten_bytes: 0,
        sent: attached.input,
        ending,
        program,
        offset: None,
        bulk: 0,
        replaying: false,
        live_from: 0,
    };
    driver.begin(&attached);
    tokio::spawn(driver.run());
    Ok(HeldTerminal {
        stream: TerminalStream {
            input,
            events: received,
            terminator: Box::new(HeldTerminator { end, pid, dial }),
        },
        note,
        size: attached.size,
    })
}

impl HeldSession {
    fn ask(&self, size: Option<TerminalSize>, resume: Option<u64>) -> Attach {
        Attach {
            client: self.client,
            control: true,
            size,
            resume,
            window: WINDOW,
            screen_first: false,
            profile: self.profile.as_ref().and_then(|now| now.borrow().clone()),
        }
    }
}

/// Ends the program and its holder, only when asked to.
struct HeldTerminator {
    end: watch::Sender<bool>,
    pid: watch::Receiver<u32>,
    dial: Arc<dyn HolderDial>,
}

impl Terminator for HeldTerminator {
    fn terminate(&self) {
        // The holder kills a program that ignores the hang-up by itself.
        self.end.send_replace(true);
    }

    fn outlives(&self) -> bool {
        true
    }

    fn foreground(&self) -> Foreground {
        match *self.pid.borrow() {
            0 => Foreground::Idle,
            pid => self.dial.foreground(pid),
        }
    }
}

/// One proven connection.
struct Link {
    reader: ReadHalf<Box<dyn Duplex>>,
    writer: WriteHalf<Box<dyn Duplex>>,
    frames: Decoder,
    buffer: Vec<u8>,
    out: Vec<u8>,
    out_at: usize,
    /// The holder takes nothing more.
    deaf: bool,
    details: Option<Details>,
}

impl Link {
    async fn open(dial: &dyn HolderDial, session: &HeldSession) -> Result<Self, HeldError> {
        let Dialled { stream, process } = dial.dial().await?;
        let (reader, writer) = tokio::io::split(stream);
        let mut link = Self {
            reader,
            writer,
            frames: Decoder::default(),
            buffer: vec![0; 64 * 1024],
            out: Vec::new(),
            out_at: 0,
            deaf: false,
            details: None,
        };
        let ours = dial.nonce()?;
        link.queue(&Frame::Hello(Hello {
            versions: VERSIONS,
            features: Vec::new(),
            nonce: ours,
        }));
        let Frame::Hello(hello) = link.next().await? else {
            return Err(HeldError::Refused);
        };
        if hello.versions.0 > VERSIONS.1 || hello.versions.1 < VERSIONS.0 {
            return Err(HeldError::Version);
        }
        let key = session.secret.key(Role::Control);
        let greeting = Greeting {
            session: session.id,
            client: ours,
            holder: hello.nonce,
            process,
        };
        link.queue(&Frame::Proof {
            role: Role::Control,
            mac: key.proof(Side::Client, Role::Control, &greeting),
        });
        // A holder that does not know the secret closes.
        let answer = match link.next().await {
            Ok(frame) => frame,
            Err(HeldError::Dial(_)) => return Err(HeldError::Refused),
            Err(error) => return Err(error),
        };
        let Frame::Proof {
            role: Role::Control,
            mac,
        } = answer
        else {
            return Err(HeldError::Refused);
        };
        if !key.verify(&mac, Side::Holder, Role::Control, &greeting) {
            return Err(HeldError::Refused);
        }
        // Where the output ends now: what comes before is not live.
        link.queue(&Frame::InfoRequest);
        Ok(link)
    }

    fn queue(&mut self, frame: &Frame) {
        if self.out_at == self.out.len() {
            self.out.clear();
            self.out_at = 0;
        }
        frame.encode_into(&mut self.out);
    }

    /// Writes some of what is queued, or reads some of what came. Safe to
    /// cancel. A failed write is not the end: what the holder said last, such
    /// as an exit, may still be here.
    async fn exchange(&mut self, read: bool) -> io::Result<()> {
        let unsent = self.out_at < self.out.len() && !self.deaf;
        tokio::select! {
            biased;
            sent = self.writer.write(&self.out[self.out_at..]), if unsent => {
                match sent {
                    Ok(sent @ 1..) => self.out_at += sent,
                    _ => self.deaf = true,
                }
            }
            read = self.reader.read(&mut self.buffer), if read || self.deaf => {
                let read = read?;
                if read == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                self.frames.push(&self.buffer[..read]);
            }
            else => std::future::pending().await,
        }
        Ok(())
    }

    /// The next frame while nothing else goes on.
    async fn next(&mut self) -> Result<Frame, HeldError> {
        let io = |error: io::Error| HeldError::Dial(error.into());
        loop {
            match self.frames.next_frame() {
                Ok(Some(Frame::Info(info))) => self.details = info.details,
                Ok(Some(frame)) => return Ok(frame),
                Ok(None) => self.exchange(true).await.map_err(io)?,
                Err(_) => return Err(HeldError::Refused),
            }
        }
    }

    async fn attached(&mut self) -> Result<Attached, HeldError> {
        loop {
            match self.next().await? {
                Frame::Attached(attached) => return Ok(attached),
                Frame::GoAway { .. } => return Err(DialError::Gone.into()),
                _ => {}
            }
        }
    }
}

struct Sent {
    seq: u64,
    bytes: zeroize::Zeroizing<Vec<u8>>,
    /// Reports the write when the last part of it reached the program.
    delivery: Option<InputDelivery>,
}

/// Runs one held session until its program ends or its holder is gone.
struct Driver {
    session: HeldSession,
    dial: Arc<dyn HolderDial>,
    link: Link,
    events: mpsc::Sender<TerminalEvent>,
    waiting: VecDeque<TerminalEvent>,
    inputs: Option<mpsc::Receiver<TerminalInput>>,
    unwritten: VecDeque<Sent>,
    unwritten_bytes: usize,
    /// The number of the last input.
    sent: u64,
    ending: watch::Receiver<bool>,
    program: watch::Sender<u32>,
    /// The size the session wants, and the one its screen has.
    size: Option<TerminalSize>,
    shown: TerminalSize,
    /// The end of the output the session has. `None` until its screen is
    /// whole: before that a new connection must begin again.
    offset: Option<u64>,
    /// `HISTORY` and `SNAPSHOT` bytes taken on this connection.
    bulk: u64,
    replaying: bool,
    /// Output before this was there before the app was.
    live_from: u64,
}

/// What a wait ended with.
enum Turn {
    Ending(bool),
    Input(Option<TerminalInput>),
    Profile(Option<Profile>),
    /// The session took an event.
    Given,
    Moved(bool),
}

/// Why the loop over one connection stopped.
enum Stop {
    /// Connect again. As the last word: it does not answer any more.
    Broken,
    /// Nobody listens to the stream any more. The program goes on.
    Left,
    Exited(Exit),
    Gone,
}

impl Driver {
    /// Takes a holder's answer to `ATTACH`, or its word that this client
    /// fell too far behind.
    fn begin(&mut self, attached: &Attached) {
        self.program.send_replace(attached.pid);
        self.replaying = match attached.resume {
            Resume::Exact => {
                // A session just started has nothing before it.
                self.offset.get_or_insert(0);
                false
            }
            Resume::CatchUp => {
                self.repaint(Repaint::Start { fresh: false });
                true
            }
            Resume::Fresh | Resume::Raw => {
                self.repaint(Repaint::Start { fresh: true });
                self.offset = None;
                attached.resume == Resume::Fresh
            }
        };
        if attached.resume == Resume::Raw {
            self.live_from = self
                .link
                .details
                .as_ref()
                .map_or(0, |details| details.offset);
            if self.live_from == 0 {
                self.repaint(Repaint::End);
            }
        }
        self.resized(attached.size);
    }

    fn repaint(&mut self, paint: Repaint) {
        self.waiting.push_back(TerminalEvent::Repaint(paint));
    }

    fn resized(&mut self, size: TerminalSize) {
        if self.shown != size {
            self.shown = size;
            self.waiting.push_back(TerminalEvent::Resized(size));
        }
    }

    async fn run(mut self) {
        let (mut reached, mut pause) = (self.offset, Duration::ZERO);
        loop {
            let began = Instant::now();
            let last = match self.serve().await {
                Stop::Broken => {
                    // A link that breaks before it carries the screen would
                    // otherwise start over at once, for ever.
                    pause = if self.offset > reached || began.elapsed() >= GREETING {
                        Duration::ZERO
                    } else {
                        (pause * 2).clamp(FIRST_WAIT, SLOWEST)
                    };
                    reached = reached.max(self.offset);
                    tokio::time::sleep(pause).await;
                    match self.reconnect().await {
                        Ok(()) => continue,
                        Err(stop) => stop,
                    }
                }
                stop => stop,
            };
            match last {
                Stop::Exited(exit) => self.finish(exit).await,
                Stop::Gone | Stop::Broken => {
                    let ended = *self.ending.borrow();
                    let event = if ended {
                        TerminalEvent::Closed
                    } else {
                        TerminalEvent::Lost
                    };
                    self.waiting.push_back(event);
                    if self.flush().await && matches!(last, Stop::Gone) {
                        // If the app dies before that, its next start tells.
                        self.events.closed().await;
                        self.dial.clear().await;
                    }
                }
                Stop::Left => debug!(id = %self.session.id, "left a kept session running"),
            }
            return;
        }
    }

    /// Hands over what is left. False when nobody takes it.
    async fn flush(&mut self) -> bool {
        while let Some(event) = self.waiting.pop_front() {
            if self.events.send(event).await.is_err() {
                return false;
            }
        }
        true
    }

    /// Reports the end, and lets the holder go once the session has it.
    async fn finish(&mut self, exit: Exit) {
        let code = exit.code.map(i32::cast_unsigned);
        self.waiting.push_back(TerminalEvent::Exited { code });
        if !self.flush().await {
            return;
        }
        // The session drops its end once it has recorded how the program
        // ended. If the app dies before that, the holder still has it.
        self.events.closed().await;
        self.link.queue(&Frame::ExitAck);
        // Until its goodbye it may not have read it.
        let told = async { while self.link.exchange(true).await.is_ok() {} };
        if timeout(GREETING, told).await.is_err() {
            debug!(id = %self.session.id, "the holder was not told that its end is known");
        }
    }

    /// Moves frames both ways until the connection or the session ends.
    async fn serve(&mut self) -> Stop {
        let mut killed = false;
        loop {
            // Everything that came, before waiting for more.
            while self.waiting.len() < WAITING {
                match self.link.frames.next_frame() {
                    Ok(Some(frame)) => {
                        if let Some(stop) = self.take(frame) {
                            return stop;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let error: FrameError = error;
                        warn!(id = %self.session.id, %error, "a holder sent a broken frame");
                        return Stop::Broken;
                    }
                }
            }
            if *self.ending.borrow() && !killed {
                killed = true;
                self.link.queue(&Frame::Kill);
            }
            let room = self.waiting.len() < WAITING;
            let typing = self.unwritten_bytes < UNWRITTEN && self.link.out.len() < UNWRITTEN;
            let turn = tokio::select! {
                biased;
                changed = self.ending.changed(), if !killed => Turn::Ending(changed.is_ok()),
                input = next_input(&mut self.inputs), if typing => Turn::Input(input),
                profile = next_profile(&mut self.session.profile) => Turn::Profile(profile),
                place = self.events.reserve(), if !self.waiting.is_empty() => {
                    let Ok(place) = place else { return Stop::Left };
                    if let Some(event) = self.waiting.pop_front() {
                        place.send(event);
                    }
                    Turn::Given
                }
                () = self.events.closed(), if self.waiting.is_empty() => return Stop::Left,
                moved = self.link.exchange(room) => Turn::Moved(moved.is_ok()),
            };
            match turn {
                // Its owner dropped it: nobody will ask any more.
                Turn::Ending(asked) => killed |= !asked,
                Turn::Input(Some(input)) => self.type_in(input),
                Turn::Input(None) => self.inputs = None,
                Turn::Profile(Some(profile)) => self.link.queue(&Frame::Profile(profile)),
                Turn::Profile(None) => self.session.profile = None,
                Turn::Given => self.acknowledge(),
                Turn::Moved(true) => {}
                Turn::Moved(false) => return Stop::Broken,
            }
        }
    }

    /// Tells the holder what the session took. With nothing waiting, that is
    /// everything that came.
    fn acknowledge(&mut self) {
        if self.waiting.is_empty() {
            self.link.queue(&Frame::Ack {
                offset: self.offset.unwrap_or(0),
                bulk: self.bulk,
            });
        }
    }

    fn take(&mut self, frame: Frame) -> Option<Stop> {
        match frame {
            Frame::Data { offset, bytes } => {
                let end = offset + bytes.len() as u64;
                if offset < self.live_from {
                    self.repaint(Repaint::Bytes(bytes));
                    if end >= self.live_from {
                        self.live_from = 0;
                        self.repaint(Repaint::End);
                    }
                } else {
                    self.waiting.push_back(TerminalEvent::Output(bytes));
                }
                self.offset = Some(end);
            }
            Frame::Resized { size, .. } => self.resized(size),
            Frame::History { bytes, .. } => {
                self.bulk += bytes.len() as u64;
                self.repaint(Repaint::Bytes(bytes));
            }
            Frame::Snapshot {
                last,
                offset,
                size,
                bytes,
                ..
            } => {
                self.resized(size);
                self.bulk += bytes.len() as u64;
                self.repaint(Repaint::Bytes(bytes));
                if last {
                    self.replaying = false;
                    self.offset = Some(offset);
                    self.repaint(Repaint::End);
                }
            }
            // It could not wait for this app, and starts over.
            Frame::Attached(attached) => self.begin(&attached),
            Frame::InputAck { seq } => self.written(seq),
            Frame::Info(info) => self.link.details = info.details,
            Frame::Exit(exit) => return Some(Stop::Exited(exit)),
            Frame::GoAway { retry: true, .. } => return Some(Stop::Broken),
            Frame::GoAway { retry: false, .. } => return Some(Stop::Gone),
            _ => {}
        }
        None
    }

    /// The program's terminal took every input up to `seq`.
    fn written(&mut self, seq: u64) {
        while let Some(first) = self.unwritten.front()
            && first.seq <= seq
        {
            if let Some(sent) = self.unwritten.pop_front() {
                self.unwritten_bytes -= sent.bytes.len();
                if let Some(delivery) = sent.delivery {
                    delivery.finished();
                }
            }
        }
    }

    fn type_in(&mut self, input: TerminalInput) {
        // Once it is in the holder's hands it cannot be taken back, so this
        // is where a guarded write is decided.
        let Some((input, delivery)) = input.at_writer() else {
            return;
        };
        let bytes = match input {
            TerminalInput::Resize(size) => {
                self.size = Some(size);
                self.link.queue(&Frame::Resize(size));
                if let Some(delivery) = delivery {
                    delivery.finished();
                }
                return;
            }
            TerminalInput::Text(text) => zeroize::Zeroizing::new(text.into_bytes()),
            TerminalInput::Data(bytes) => zeroize::Zeroizing::new(bytes),
            TerminalInput::Secret(secret) => zeroize::Zeroizing::new(secret.as_bytes().to_vec()),
            TerminalInput::SecretBytes(bytes) => bytes,
            // `at_writer` takes the one wrapper off.
            TerminalInput::Pending(..) => return,
        };
        let parts = bytes.chunks(MAX_CHUNK);
        let count = parts.len();
        let mut delivery = delivery;
        if count == 0
            && let Some(delivery) = delivery.take()
        {
            delivery.finished();
        }
        for (n, part) in parts.enumerate() {
            self.sent += 1;
            let sent = Sent {
                seq: self.sent,
                bytes: zeroize::Zeroizing::new(part.to_vec()),
                delivery: if n + 1 == count {
                    delivery.take()
                } else {
                    None
                },
            };
            self.send_input(&sent);
            self.unwritten_bytes += sent.bytes.len();
            self.unwritten.push_back(sent);
        }
    }

    fn send_input(&mut self, sent: &Sent) {
        self.link.queue(&Frame::Input {
            seq: sent.seq,
            bytes: sent.bytes.to_vec(),
        });
    }

    /// Connects again after a break, and goes on where the output stopped.
    async fn reconnect(&mut self) -> Result<(), Stop> {
        let until = Instant::now() + self.dial.patience();
        let mut wait = FIRST_WAIT;
        // What the session was not given yet stays in order before the rest.
        loop {
            if self.events.is_closed() {
                return Err(Stop::Left);
            }
            let resume = self.offset.filter(|_| !self.replaying);
            let opened = timeout(GREETING, async {
                let mut link = Link::open(&*self.dial, &self.session).await?;
                link.queue(&Frame::Attach(self.session.ask(self.size, resume)));
                let attached = link.attached().await?;
                Ok::<_, HeldError>((link, attached))
            })
            .await;
            match opened {
                Ok(Ok((link, attached))) => {
                    debug!(id = %self.session.id, resume = ?attached.resume, "connected again");
                    self.link = link;
                    self.bulk = 0;
                    self.begin(&attached);
                    self.sent = self.sent.max(attached.input);
                    // What it has already counts until it says that the
                    // program took it.
                    for sent in std::mem::take(&mut self.unwritten) {
                        if sent.seq > attached.input {
                            self.send_input(&sent);
                        }
                        self.unwritten.push_back(sent);
                    }
                    return Ok(());
                }
                Ok(Err(HeldError::Dial(DialError::Gone))) => return Err(Stop::Gone),
                Ok(Err(HeldError::Version)) => return Err(Stop::Broken),
                // A refusal looks like a connection that broke again, and it
                // was accepted before.
                Ok(Err(error)) => debug!(id = %self.session.id, %error, "not connected yet"),
                Err(_) => debug!(id = %self.session.id, "no answer yet"),
            }
            if Instant::now() + wait > until {
                return Err(Stop::Broken);
            }
            tokio::time::sleep(wait).await;
            wait = (wait * 2).min(SLOWEST);
        }
    }
}

/// The next change of the profile, `None` once there will be none.
async fn next_profile(profile: &mut Option<watch::Receiver<Option<Profile>>>) -> Option<Profile> {
    let Some(now) = profile else {
        return std::future::pending().await;
    };
    loop {
        now.changed().await.ok()?;
        if let Some(profile) = &*now.borrow_and_update() {
            return Some(profile.clone());
        }
    }
}

/// The next input, or never once there will be none.
async fn next_input(inputs: &mut Option<mpsc::Receiver<TerminalInput>>) -> Option<TerminalInput> {
    match inputs {
        Some(inputs) => inputs.recv().await,
        None => std::future::pending().await,
    }
}

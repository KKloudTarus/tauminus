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
use std::time::{Duration, SystemTime};

use tauminus_domain::TerminalSize;
use tauminus_domain::hold::{
    Attach, Attached, Decoder, Details, Exit, Frame, FrameError, Greeting, HeldId, Hello,
    INPUT_QUEUE, Launch, MAX_CHUNK, Nonce, Profile, RING, Resume, Rgb, Role, Secret, Side,
    StartFailure, Upgrade, VERSIONS, WINDOW, feature, input_cost,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::{Instant, timeout};
use tracing::{debug, warn};

use crate::ports::{
    BoxFuture, Foreground, InputDelivery, ProbeRoot, QueueFence, Repaint, TerminalEvent,
    TerminalInput, TerminalStream, Terminator,
};

/// How long a holder may take to answer a new connection.
const GREETING: Duration = Duration::from_secs(10);
/// Tries again after this, twice as long each time up to [`SLOWEST`].
const FIRST_WAIT: Duration = Duration::from_millis(50);
const SLOWEST: Duration = Duration::from_secs(2);
/// A broken link can look like a refusal. This many in a row do not.
const REFUSALS: u32 = 10;
/// A link that is back sooner is not worth a word.
const SHORT: Duration = Duration::from_millis(500);
/// Output given to the session and not taken by it yet, in events.
const EVENTS: usize = 4;
/// Events waiting for a place among those. The socket is not read past it.
const WAITING: usize = 4;
/// Input messages waiting to be sent.
const INPUTS: usize = 64;
/// Input the holder has not written to the program yet, by [`input_cost`]. Below
/// what it keeps, so a connection made again can send all of it once more.
const UNWRITTEN: usize = INPUT_QUEUE / 2;
/// A password that did not arrive within this is not sent again: whatever
/// asked for it may be gone.
const SECRET: Duration = Duration::from_secs(5);
/// Scrollback a holder may send at once. It keeps at most the half of it, and
/// ends what it began.
const MOST_ROWS: usize = 2 * Launch::MAX_HISTORY as usize + 2 * MAX_CHUNK;
/// The largest screen a holder paints.
const MOST_SCREEN: usize = 32 * 1024 * 1024;
/// How long a holder may take to end its session: a few seconds more than its
/// program gets.
const ENDING: Duration = Duration::from_secs(12);
/// How long a holder may take to become another release and be shown again.
const RENEWAL: Duration = Duration::from_secs(30);

/// Bytes of scrollback a new session keeps for the app's next start: on a
/// saved host, or `None` for this computer.
pub type HistoryLimit = Arc<dyn Fn(Option<&tauminus_domain::HostId>) -> u32 + Send + Sync>;

/// The three numbers of a release.
pub(crate) fn numbers(version: &str) -> Option<[u32; 3]> {
    let mut parts = version.split('.').map(|part| part.parse().ok());
    let three = [parts.next()??, parts.next()??, parts.next()??];
    parts.next().is_none().then_some(three)
}

/// Whether a session kept by `release` can go on with `newer`.
#[must_use]
pub fn is_older(release: &str, newer: &str) -> bool {
    matches!((numbers(release), numbers(newer)), (Some(a), Some(b)) if a < b)
}

/// How an update of kept sessions went.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Renewed {
    pub done: usize,
    /// Why each of the others stays as it is.
    pub failed: Vec<String>,
}

/// Has the sessions of `host`, or of this computer, that an older release
/// keeps go on with one of `to`. Each is tried in turn, for the same version
/// built for other machines. One session at a time: when a release does not
/// work somewhere, the others are still what they were.
pub async fn renew_older(
    sessions: &crate::SessionManager,
    host: Option<&tauminus_domain::HostId>,
    to: &[Upgrade],
) -> Renewed {
    let mut renewed = Renewed::default();
    let Some(newer) = to.first().map(|to| to.version.as_str()) else {
        return renewed;
    };
    for one in sessions.list() {
        let old = one.keeper.is_some_and(|release| is_older(&release, newer));
        if !old || one.meta.saved_host() != host {
            continue;
        }
        match sessions.renew(one.id, to.to_vec()).await {
            Ok(()) => renewed.done += 1,
            Err(why) => {
                warn!(id = %one.id, why, "a kept session stays on its release");
                renewed.failed.push(why);
            }
        }
    }
    renewed
}

/// The colours a program may ask its terminal for.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Looks {
    pub foreground: Option<Rgb>,
    pub background: Option<Rgb>,
    pub cursor: Option<Rgb>,
    pub palette: Vec<Rgb>,
}

/// What the terminals of this app say about themselves: what xterm.js
/// answers, so that a program sees the same terminal with and without a
/// holder.
#[must_use]
pub fn profile(looks: &Looks) -> Profile {
    Profile {
        primary: vec![1, 2],
        secondary: vec![0, 276, 0],
        version: String::new(),
        foreground: looks.foreground,
        background: looks.background,
        cursor: looks.cursor,
        palette: looks.palette.clone(),
        modes: vec![
            1, 6, 7, 8, 9, 12, 25, 45, 47, 66, 67, 1000, 1002, 1003, 1004, 1005, 1006, 1015, 1016,
            1047, 1048, 1049, 2004, 2026,
        ],
        cell: None,
    }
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

    /// Whether other sessions of the user share the way there.
    fn shared(&self) -> bool {
        false
    }

    /// Bytes nobody can guess, new at every call. This crate has no source
    /// of its own.
    fn nonce(&self) -> Result<Nonce, DialError>;

    /// Clears what a holder that is gone left behind. Called once, after the
    /// session has recorded that it was lost.
    fn clear(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// A displayed warning or explicit close may dismiss its durable record.
    fn clear_confirmed(&self) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async {
            self.clear().await;
            Ok(())
        })
    }

    /// The program of a holder that is gone, if it goes on without a
    /// terminal. An error when nobody can tell now.
    fn orphan(&self) -> BoxFuture<'_, Result<Option<u32>, String>> {
        Box::pin(std::future::ready(Ok(None)))
    }

    /// The last conclusive discovery result. An error when none was known.
    fn known_orphan(&self) -> Result<Option<u32>, String> {
        Err("no conclusive discovery result was kept".into())
    }

    /// Called once the holder was told that the end of its program is known.
    fn over(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// The user ends the session. Called before its holder is told: the
    /// connection may be dead without anybody knowing, and the app may be gone
    /// before that shows.
    fn ending(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// The session ends, and `preserve_recovery` is an automatic close that
    /// must keep an unread warning.
    fn closing(&self, preserve_recovery: bool) -> BoxFuture<'_, ()> {
        if preserve_recovery {
            Box::pin(std::future::ready(()))
        } else {
            self.ending()
        }
    }

    /// The user ended the session while its holder cannot be reached. True
    /// when this sees to it later, so nobody has to wait.
    fn end_later(&self) -> BoxFuture<'_, bool> {
        Box::pin(std::future::ready(false))
    }

    /// The same for a close that keeps any survivor warning.
    fn end_later_for(&self, preserve_recovery: bool) -> BoxFuture<'_, bool> {
        if preserve_recovery {
            // No ordinary ending for a close that must keep a warning.
            Box::pin(std::future::ready(true))
        } else {
            self.end_later()
        }
    }

    /// A warning is retained: its saved row must not stay marked as ending.
    fn keep_recovery(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::ready(()))
    }

    /// What runs in front of the program `pid`, where that can be read.
    fn foreground(&self, _pid: u32) -> Foreground {
        Foreground::Idle
    }

    /// The root the passive observer reads for the program `pid`, valid while
    /// this lives. `None` where nobody may look, or can.
    fn probe_root(&self, _pid: u32) -> Option<ProbeRoot> {
        None
    }
}

/// What the user is told of such a program.
pub(crate) fn orphan_words(pid: Option<u32>) -> String {
    let process = pid.map_or_else(String::new, |pid| format!(" (process {pid})"));
    format!(
        "This session was lost: the process that kept it is gone. Its program still \
         runs{process}, without a terminal."
    )
}

/// What the app knows of a session it attaches to.
#[derive(Debug, Clone)]
pub struct HeldSession {
    pub id: HeldId,
    pub secret: Secret,
    /// The window's, for a session that starts now. `None` for one from before.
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
    /// The decision to start it no longer held. Nothing runs.
    #[error("the saved hosts changed")]
    Withheld,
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
    attach_under(dial, session, None).await
}

/// As [`attach`], starting the program only while the decision of `fence`
/// holds.
///
/// # Errors
/// As there, and [`HeldError::Withheld`].
pub async fn attach_under(
    dial: Arc<dyn HolderDial>,
    session: HeldSession,
    fence: Option<&dyn QueueFence>,
) -> Result<HeldTerminal, HeldError> {
    let mut link = timeout(GREETING, Link::open(&*dial, &session))
        .await
        .map_err(|_| HeldError::Silent)??;
    // One that starts now has nothing to draw. A screen would replace what a
    // pane shows from before this session.
    let nothing = session.size.map(|_| 0);
    let start = Frame::Attach(session.ask(session.size, nothing, dial.shared()));
    match fence {
        None => link.queue(&start),
        Some(fence) => fence
            .hold(&mut || link.queue(&start))
            .map_err(|_| HeldError::Withheld)?,
    }
    let attached = timeout(GREETING, link.attached())
        .await
        .map_err(|_| HeldError::Silent)?
        .map_err(|error| match error {
            // It was asked by now, and may have started the program.
            HeldError::Refused => HeldError::Silent,
            error => error,
        })?;
    if let Some(failure) = attached.failure {
        return Err(HeldError::Start(failure));
    }
    let details = link.details.as_mut();
    let note = details.map_or_else(Vec::new, |details| std::mem::take(&mut details.note));
    let (stream, ends) = ends(&dial);
    let size = attached.size;
    tokio::spawn(Driver::new(dial, session, ends, link, &attached, Some(size)).run());
    Ok(HeldTerminal { stream, note, size })
}

/// Goes on with a session whose holder may be out of reach for now: its
/// stream says nothing until then, and what is typed waits.
pub fn attach_later(dial: Arc<dyn HolderDial>, session: HeldSession) -> TerminalStream {
    let (stream, mut ends) = ends(&dial);
    tokio::spawn(async move {
        let ask = session.ask(session.size, None, dial.shared());
        match connect(&*dial, &session, ask, &mut ends).await {
            // It never ran, so nothing of it is left to see.
            Ok((_, attached)) if attached.failure.is_some() => {
                let _ = ends.events.send(TerminalEvent::Lost).await;
            }
            Ok((link, attached)) => {
                // Nobody could say its size before.
                Driver::new(dial, session, ends, link, &attached, None)
                    .run()
                    .await;
            }
            Err(stop) => ends.leave(&*dial, VecDeque::new(), &stop).await,
        }
    });
    stream
}

/// The holder's side of a session's stream.
struct Ends {
    recovery: Arc<std::sync::Mutex<Option<String>>>,
    /// An automatic close must not end a surviving program or clean up its
    /// warning.
    preserve_recovery: Arc<std::sync::atomic::AtomicBool>,
    events: mpsc::Sender<TerminalEvent>,
    inputs: mpsc::Receiver<TerminalInput>,
    ending: watch::Receiver<bool>,
    program: watch::Sender<u32>,
    /// The release of the holder, where it can become another one.
    release: watch::Sender<Option<String>>,
    renewals: mpsc::Receiver<Renewal>,
    /// Counts the views that lack the scrollback.
    replays: watch::Receiver<u64>,
    /// The session was told that its holder cannot be reached.
    away: bool,
}

impl Ends {
    /// The user ended the session.
    fn ended(&self) -> bool {
        *self.ending.borrow()
    }

    fn preserving_recovery(&self) -> bool {
        self.preserve_recovery
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Hands over what is left. False when nobody takes it.
    async fn flush(&self, waiting: &mut VecDeque<TerminalEvent>) -> bool {
        while let Some(event) = waiting.pop_front() {
            if self.events.send(event).await.is_err() {
                return false;
            }
        }
        true
    }

    /// The last word of a session without a holder to talk to.
    async fn leave(&self, dial: &dyn HolderDial, mut waiting: VecDeque<TerminalEvent>, why: &Stop) {
        if matches!(why, Stop::Left) {
            return;
        }
        let gone = matches!(why, Stop::Gone);
        let mut left = if gone {
            dial.orphan()
                .await
                .or_else(|why| dial.known_orphan().map_err(|_| why))
        } else {
            Ok(None)
        };
        if matches!(left, Ok(Some(_))) {
            // Its terminal just closed, and most programs end with that.
            tokio::time::sleep(Duration::from_secs(1)).await;
            left = dial.orphan().await.or(left);
        }
        // What is left of it stays then, and the next start of the app tells.
        let unsure = left.is_err();
        let orphan = left.ok().flatten();
        let preserve = self.preserving_recovery();
        if (unsure || orphan.is_some()) && self.ended() && !preserve && dial.end_later().await {
            waiting.push_back(TerminalEvent::Closed);
            self.flush(&mut waiting).await;
            return;
        }
        let retain = (preserve || !self.ended()) && (unsure || orphan.is_some());
        if retain {
            if preserve {
                dial.keep_recovery().await;
            }
            let message = if unsure {
                "This session was lost. Its program may still run; its state could not be checked."
                    .to_owned()
            } else {
                orphan_words(orphan)
            };
            *self
                .recovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(message.clone());
            let words = format!("\x1b[0m\r\n{message}\r\n");
            waiting.extend(
                [
                    Repaint::Start { fresh: false },
                    Repaint::Bytes(words.into_bytes()),
                    Repaint::End { same: false },
                ]
                .map(TerminalEvent::Repaint),
            );
        }
        waiting.push_back(if self.ended() && !retain {
            TerminalEvent::Closed
        } else {
            TerminalEvent::Lost
        });
        let told = self.flush(&mut waiting).await;
        if gone && !unsure && !retain && (told || self.ended()) {
            // If the app dies before that, its next start tells.
            self.events.closed().await;
            dial.clear().await;
        }
    }

    /// Waits before another try. The user may end the session meanwhile.
    async fn pause(&mut self, wait: Duration) {
        let ended = self.ended();
        let ending = async {
            if ended || self.ending.wait_for(|end| *end).await.is_err() {
                std::future::pending::<()>().await;
            }
        };
        let left = async {
            if ended {
                std::future::pending::<()>().await;
            }
            self.events.closed().await;
        };
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = ending => {}
            () = left => {}
        }
    }
}

/// Asks a holder to become one of these releases.
struct Renewal {
    to: VecDeque<Upgrade>,
    /// The one it was asked for last.
    asked: Option<Upgrade>,
    /// The connection it was asked on is gone.
    moved: bool,
    reply: oneshot::Sender<Result<(), String>>,
}

impl Renewal {
    fn end(self, result: Result<(), String>) {
        // Whoever asked may have stopped waiting.
        let _ = self.reply.send(result);
    }
}

fn ends(dial: &Arc<dyn HolderDial>) -> (TerminalStream, Ends) {
    let recovery = Arc::new(std::sync::Mutex::new(None));
    let preserve_recovery = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (events, received) = mpsc::channel(EVENTS);
    let (input, inputs) = mpsc::channel(INPUTS);
    let (end, ending) = watch::channel(false);
    let (program, pid) = watch::channel(0);
    let (release, now) = watch::channel(None);
    let (renew, renewals) = mpsc::channel(1);
    let (replay, replays) = watch::channel(0);
    let dial = Arc::clone(dial);
    let stream = TerminalStream {
        input,
        events: received,
        terminator: Box::new(HeldTerminator {
            recovery: Arc::clone(&recovery),
            preserve_recovery: Arc::clone(&preserve_recovery),
            end,
            pid,
            dial,
            release: now,
            renew,
            replay,
        }),
    };
    let ends = Ends {
        recovery,
        preserve_recovery,
        events,
        inputs,
        ending,
        program,
        release,
        renewals,
        replays,
        away: false,
    };
    (stream, ends)
}

impl HeldSession {
    fn ask(&self, size: Option<TerminalSize>, resume: Option<u64>, shared: bool) -> Attach {
        Attach {
            client: self.client,
            control: true,
            size,
            resume,
            all: false,
            window: WINDOW,
            screen_first: false,
            shared,
            profile: self.profile.as_ref().and_then(|now| now.borrow().clone()),
        }
    }
}

/// Ends the program and its holder, only when asked to.
struct HeldTerminator {
    recovery: Arc<std::sync::Mutex<Option<String>>>,
    preserve_recovery: Arc<std::sync::atomic::AtomicBool>,
    end: watch::Sender<bool>,
    pid: watch::Receiver<u32>,
    dial: Arc<dyn HolderDial>,
    release: watch::Receiver<Option<String>>,
    renew: mpsc::Sender<Renewal>,
    replay: watch::Sender<u64>,
}

impl Terminator for HeldTerminator {
    fn recovery(&self) -> Option<Arc<dyn crate::ports::SessionRecovery>> {
        let warning = self
            .recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()?;
        Some(Arc::new(HeldRecovery {
            dial: Arc::clone(&self.dial),
            warning,
        }))
    }

    fn terminate(&self) {
        // The holder kills a program that ignores the hang-up by itself.
        self.end.send_replace(true);
    }

    fn close(&self, preserve_recovery: bool) {
        self.preserve_recovery
            .store(preserve_recovery, std::sync::atomic::Ordering::Release);
        self.terminate();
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

    fn probe_root(&self) -> Option<ProbeRoot> {
        match *self.pid.borrow() {
            0 => None,
            pid => self.dial.probe_root(pid),
        }
    }

    fn replay(&self) {
        self.replay.send_modify(|views| *views += 1);
    }

    fn keeper(&self) -> Option<String> {
        self.release.borrow().clone()
    }

    fn renew(&self, to: Vec<Upgrade>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let (reply, done) = oneshot::channel();
            let renewal = Renewal {
                to: to.into(),
                asked: None,
                moved: false,
                reply,
            };
            if self.renew.try_send(renewal).is_err() {
                return Err("it cannot be reached now".into());
            }
            match timeout(RENEWAL, done).await {
                Ok(Ok(result)) => result,
                Ok(Err(_)) => Err("the session ended".into()),
                Err(_) => Err("it did not answer in time".into()),
            }
        })
    }
}

struct HeldRecovery {
    dial: Arc<dyn HolderDial>,
    warning: String,
}

impl crate::ports::SessionRecovery for HeldRecovery {
    fn warning(&self) -> Option<&str> {
        Some(&self.warning)
    }
    fn dismiss(&self, _: tauminus_domain::SessionId) -> BoxFuture<'_, Result<(), String>> {
        self.dial.clear_confirmed()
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
    /// It can become another release.
    renews: bool,
    release: String,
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
            renews: false,
            release: String::new(),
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
        link.renews = hello.features.iter().any(|one| one == feature::UPGRADE);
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
        // What is sent goes once it is half of it, so each byte moves at most
        // once on average.
        if self.out_at >= self.unsent() {
            self.out.drain(..self.out_at);
            self.out_at = 0;
        }
        frame.encode_into(&mut self.out);
    }

    /// Bytes that wait to be sent.
    fn unsent(&self) -> usize {
        self.out.len() - self.out_at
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
                Ok(Some(Frame::Info(info))) => {
                    self.details = info.details;
                    self.release = info.holder;
                }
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

/// A time whose age also counts what a computer slept.
#[derive(Debug, Clone, Copy)]
struct Moment(Instant, SystemTime);

impl Moment {
    fn now() -> Self {
        Self(Instant::now(), SystemTime::now())
    }

    fn age(self) -> Duration {
        self.0.elapsed().max(self.1.elapsed().unwrap_or_default())
    }
}

struct Sent {
    seq: u64,
    bytes: zeroize::Zeroizing<Vec<u8>>,
    /// Reports the write when the last part of it reached the program.
    delivery: Option<InputDelivery>,
    /// When it came, for a password.
    secret: Option<Moment>,
}

/// Runs one held session until its program ends or its holder is gone.
struct Driver {
    session: HeldSession,
    dial: Arc<dyn HolderDial>,
    link: Link,
    ends: Ends,
    waiting: VecDeque<TerminalEvent>,
    /// Nobody will type any more.
    untyped: bool,
    unwritten: VecDeque<Sent>,
    unwritten_cost: usize,
    /// The number of the last input.
    sent: u64,
    /// The size the session wants, and the one its screen has.
    size: Option<TerminalSize>,
    shown: Option<TerminalSize>,
    /// The end of the output the session has. `None` until its screen is
    /// whole: before that a new connection must begin again.
    offset: Option<u64>,
    /// The end of the output the session was given, without a gap. A screen
    /// can start a little before it. `None` when what the session knows was
    /// painted over and is not whole yet.
    heard: Option<u64>,
    /// `HISTORY` and `SNAPSHOT` bytes taken since `ATTACHED`, and the output
    /// that came before a screen.
    bulk: u64,
    /// The offset and the `bulk` that the holder was told last.
    acked: (u64, u64),
    painting: Option<Painting>,
    /// Everything was asked for on this connection. What comes until
    /// `ATTACHED` still belongs to what was before.
    asked: bool,
    /// Output before this was there before the app was.
    live_from: u64,
    /// The bytes of it that came.
    early: usize,
    /// What the user asked for and was not told about yet.
    renewal: Option<Renewal>,
    /// The last frame of rows ended in the middle of one. `None` before the
    /// first, which only clears the terminal.
    row_open: Option<bool>,
}

/// A picture of the session that is on its way.
struct Painting {
    /// It replaces everything.
    fresh: bool,
    /// Bytes of scrollback and of the screen so far.
    rows: usize,
    screen: usize,
}

/// What a wait ended with.
enum Turn {
    /// The user ended it, and its holder does not.
    Overdue,
    Ending(bool),
    Input(Option<TerminalInput>),
    Profile(Option<Profile>),
    Renew(Renewal),
    Replay,
    /// The session took an event.
    Given,
    Moved(bool),
}

/// Why the loop over one connection stopped.
enum Stop {
    /// Connect again. As the last word: it does not answer any more.
    Broken,
    /// The user ended it, and its holder will be told when it can be reached.
    Later,
    /// Nobody listens to the stream any more. The program goes on.
    Left,
    Exited(Exit),
    Gone,
}

impl Driver {
    fn new(
        dial: Arc<dyn HolderDial>,
        session: HeldSession,
        ends: Ends,
        link: Link,
        attached: &Attached,
        shown: Option<TerminalSize>,
    ) -> Self {
        let mut driver = Self {
            size: session.size,
            shown,
            session,
            dial,
            link,
            ends,
            waiting: VecDeque::new(),
            untyped: false,
            unwritten: VecDeque::new(),
            unwritten_cost: 0,
            sent: attached.input,
            offset: None,
            heard: None,
            bulk: 0,
            acked: (0, 0),
            painting: None,
            asked: false,
            live_from: 0,
            early: 0,
            renewal: None,
            row_open: None,
        };
        // It is painted from the start now, for whoever asked.
        driver.ends.replays.borrow_and_update();
        driver.back();
        driver.begin(attached);
        driver
    }

    /// Takes a holder's answer to `ATTACH`, or its word that this client
    /// fell too far behind.
    fn begin(&mut self, attached: &Attached) {
        self.ends.program.send_replace(attached.pid);
        let release = self.link.renews.then(|| self.link.release.clone());
        self.ends.release.send_replace(release);
        (self.row_open, self.early) = (None, 0);
        let paint = |fresh| {
            Some(Painting {
                fresh,
                rows: 0,
                screen: 0,
            })
        };
        self.painting = match attached.resume {
            Resume::Exact => {
                if self.painting.as_ref().is_some_and(|last| last.fresh) {
                    // The rest of that picture is not coming.
                    self.repaint(Repaint::Start { fresh: true });
                    self.repaint(Repaint::End { same: true });
                }
                // A session just started has nothing before it.
                let heard = *self.heard.get_or_insert(0);
                self.offset.get_or_insert(heard);
                None
            }
            Resume::CatchUp => {
                self.repaint(Repaint::Start { fresh: false });
                self.heard = None;
                paint(false)
            }
            Resume::Fresh => {
                self.repaint(Repaint::Start { fresh: true });
                self.offset = None;
                paint(true)
            }
            Resume::Raw => {
                self.repaint(Repaint::Start { fresh: true });
                (self.offset, self.heard) = (None, None);
                None
            }
        };
        // What it counts from now on.
        self.acked = self.taken();
        if attached.resume == Resume::Raw {
            self.live_from = self
                .link
                .details
                .as_ref()
                .map_or(0, |details| details.offset);
            if self.live_from == 0 {
                self.repaint(Repaint::End { same: false });
            }
        }
        self.resized(attached.size);
    }

    /// The holder can be reached again.
    fn back(&mut self) {
        if std::mem::take(&mut self.ends.away) {
            self.waiting.push_back(TerminalEvent::Away(false));
        }
    }

    fn repaint(&mut self, paint: Repaint) {
        self.waiting.push_back(TerminalEvent::Repaint(paint));
    }

    fn resized(&mut self, size: TerminalSize) {
        if self.shown != Some(size) {
            self.shown = Some(size);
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
                Stop::Gone | Stop::Broken | Stop::Later => {
                    self.ends.leave(&*self.dial, self.waiting, &last).await;
                }
                Stop::Left => debug!(id = %self.session.id, "left a kept session running"),
            }
            return;
        }
    }

    /// Reports the end, and lets the holder go once the session has it.
    async fn finish(&mut self, exit: Exit) {
        let code = exit.code.map(i32::cast_unsigned);
        self.waiting.push_back(TerminalEvent::Exited { code });
        if !self.ends.flush(&mut self.waiting).await && !self.ends.ended() {
            return;
        }
        // The session drops its end once it has recorded how the program
        // ended. If the app dies before that, the holder still has it.
        self.ends.events.closed().await;
        self.link.queue(&Frame::ExitAck);
        // Until its goodbye it may not have read it.
        let told = async { while self.link.exchange(true).await.is_ok() {} };
        if timeout(GREETING, told).await.is_err() {
            debug!(id = %self.session.id, "the holder was not told that its end is known");
        }
        self.dial.over().await;
    }

    /// Moves frames both ways until the connection or the session ends.
    async fn serve(&mut self) -> Stop {
        let ending = self.ends.ending.clone();
        let mut killed = false;
        let mut overdue = None;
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
            self.renewed();
            // Output already given counts for nothing, but takes room in what a holder may send.
            if self.taken() != self.acked {
                self.acknowledge();
            }
            let ended = self.ends.ended();
            if ended && !killed {
                killed = true;
                self.dial.closing(self.ends.preserving_recovery()).await;
                self.link.queue(&Frame::Kill);
                overdue = Some(Instant::now() + ENDING);
            }
            if ended && !self.waiting.is_empty() && self.ends.events.is_closed() {
                // The holder still has to hear it, and to say how it ended.
                self.waiting.clear();
                self.acknowledge();
            }
            let room = self.waiting.len() < WAITING;
            let typing = self.unwritten_cost < UNWRITTEN && self.link.unsent() < UNWRITTEN;
            // Painters are served by a picture; an update ends with a new connection.
            let whole = self.offset.is_some() && self.painting.is_none() && self.live_from == 0;
            let paint = whole && !self.asked && self.renewal.is_none() && !killed;
            let late = overdue.map(tokio::time::sleep_until);
            let late = async {
                match late {
                    Some(late) => late.await,
                    None => std::future::pending().await,
                }
            };
            let turn = tokio::select! {
                biased;
                () = late => Turn::Overdue,
                changed = self.ends.ending.changed(), if !killed => Turn::Ending(changed.is_ok()),
                input = self.ends.inputs.recv(), if typing && !self.untyped => Turn::Input(input),
                profile = next_profile(&mut self.session.profile) => Turn::Profile(profile),
                Some(renewal) = self.ends.renewals.recv(), if self.renewal.is_none() => Turn::Renew(renewal),
                Ok(()) = self.ends.replays.changed(), if paint => Turn::Replay,
                place = self.ends.events.reserve(), if !self.waiting.is_empty() => {
                    let Ok(place) = place else {
                        if self.ends.ended() {
                            continue;
                        }
                        return Stop::Left;
                    };
                    if let Some(event) = self.waiting.pop_front() {
                        place.send(event);
                    }
                    Turn::Given
                }
                () = left(&self.ends.events, &ending), if !ended && self.waiting.is_empty() => return Stop::Left,
                moved = self.link.exchange(room) => Turn::Moved(moved.is_ok()),
            };
            match turn {
                // Its owner dropped it: nobody will ask any more.
                Turn::Ending(asked) => killed |= !asked,
                Turn::Input(Some(input)) => self.type_in(input),
                Turn::Input(None) => self.untyped = true,
                Turn::Profile(Some(profile)) => self.link.queue(&Frame::Profile(profile)),
                Turn::Profile(None) => self.session.profile = None,
                // Whoever asked was told by now that it did not work.
                Turn::Renew(renewal) if renewal.reply.is_closed() => {}
                Turn::Renew(renewal) => {
                    self.renewal = Some(renewal);
                    self.ask_to_renew("no release is known");
                }
                Turn::Replay => {
                    let mut ask = self.session.ask(self.size, self.heard, self.dial.shared());
                    ask.all = true;
                    self.link.queue(&Frame::Attach(ask));
                    self.asked = true;
                }
                Turn::Overdue => {
                    // It stands still, or the link is dead without a word.
                    let preserve = self.ends.preserving_recovery();
                    if self.dial.end_later_for(preserve).await {
                        return Stop::Later;
                    }
                    overdue = Some(Instant::now() + ENDING);
                }
                Turn::Given => self.acknowledge(),
                Turn::Moved(true) => {}
                Turn::Moved(false) => return Stop::Broken,
            }
        }
    }

    /// Asks for the next release there is, or says why it stays as it is.
    fn ask_to_renew(&mut self, refused: &str) {
        let Some(mut renewal) = self.renewal.take() else {
            return;
        };
        if renewal.reply.is_closed() {
            return;
        }
        let Some(next) = renewal.to.pop_front() else {
            return renewal.end(Err(refused.to_owned()));
        };
        self.link.queue(&Frame::Upgrade(next.clone()));
        renewal.asked = Some(next);
        self.renewal = Some(renewal);
    }

    /// Says how an update went, once the session is whole again after it.
    fn renewed(&mut self) {
        let whole = self.offset.is_some() && self.painting.is_none() && self.waiting.is_empty();
        let Some(renewal) = self.renewal.take_if(|one| one.moved && whole) else {
            return;
        };
        let is = renewal.asked.as_ref().map(|to| &to.version) == Some(&self.link.release);
        renewal.end(if is {
            Ok(())
        } else {
            Err("the connection broke before it could".into())
        });
    }

    /// Tells the holder what the session took. With nothing waiting, that is
    /// everything that came.
    fn acknowledge(&mut self) {
        if self.waiting.is_empty() && !self.asked {
            self.acked = self.taken();
            let (offset, bulk) = self.acked;
            self.link.queue(&Frame::Ack { offset, bulk });
        }
    }

    /// How far the output came, and the bytes of pictures.
    fn taken(&self) -> (u64, u64) {
        (self.offset.unwrap_or(0), self.bulk)
    }

    fn take(&mut self, frame: Frame) -> Option<Stop> {
        match frame {
            Frame::Data { offset, bytes } => {
                let end = offset.saturating_add(bytes.len() as u64);
                if self.painting.is_some() {
                    // Before the screen comes the output it shows and the
                    // session was not given.
                    self.bulk += bytes.len() as u64;
                    self.heard = self.heard.filter(|&heard| offset <= heard);
                    if self.heard.is_some() {
                        self.output(offset, bytes);
                    }
                    return None;
                }
                if offset < self.live_from {
                    self.early += bytes.len();
                    if self.early > RING + MAX_CHUNK {
                        return Some(self.too_much());
                    }
                    self.repaint(Repaint::Bytes(bytes));
                    self.heard = Some(end);
                    if end >= self.live_from {
                        self.live_from = 0;
                        self.repaint(Repaint::End { same: false });
                    }
                } else {
                    self.output(offset, bytes);
                }
                self.offset = Some(end);
            }
            Frame::Resized { size, .. } => self.resized(size),
            Frame::History { bytes, skipped, .. } => {
                self.bulk += bytes.len() as u64;
                // It comes only with a picture that was announced.
                let Some(painting) = &mut self.painting else {
                    return Some(self.too_much());
                };
                let say = (skipped > 0).then(|| {
                    let end = if self.row_open == Some(true) {
                        "\r\n"
                    } else {
                        ""
                    };
                    format!("{end}\x1b[0;2m{skipped} earlier lines were not kept\x1b[0m\r\n")
                });
                painting.rows += bytes.len() + say.as_ref().map_or(0, String::len);
                if painting.rows > MOST_ROWS {
                    return Some(self.too_much());
                }
                if let Some(say) = say {
                    self.repaint(Repaint::Rows(say.into_bytes()));
                }
                self.row_open = Some(self.row_open.is_some() && !bytes.ends_with(b"\n"));
                self.repaint(Repaint::Rows(bytes));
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
                let Some(painting) = &mut self.painting else {
                    return Some(self.too_much());
                };
                let fresh = painting.fresh;
                painting.screen += bytes.len();
                if painting.screen > MOST_SCREEN {
                    return Some(self.too_much());
                }
                self.repaint(Repaint::Bytes(bytes));
                if last {
                    let same = fresh && self.heard.is_some_and(|heard| offset <= heard);
                    if !same {
                        self.heard = Some(offset);
                    }
                    self.painting = None;
                    self.offset = Some(offset);
                    self.repaint(Repaint::End { same });
                    if fresh {
                        // For whoever asked meanwhile too.
                        self.ends.replays.mark_unchanged();
                    }
                }
            }
            // It could not wait for this app, or was asked, and starts over.
            Frame::Attached(attached) => {
                if std::mem::take(&mut self.asked) {
                    self.bulk = 0;
                }
                self.begin(&attached);
            }
            Frame::InputAck { seq } => self.written(seq),
            Frame::Info(info) => self.link.details = info.details,
            Frame::UpgradeFailed(reason) => {
                warn!(id = %self.session.id, reason, "a holder stays as it is");
                self.ask_to_renew(&reason);
            }
            Frame::Exit(exit) => return Some(Stop::Exited(exit)),
            Frame::GoAway { retry: true, .. } => return Some(Stop::Broken),
            Frame::GoAway { retry: false, .. } => return Some(Stop::Gone),
            _ => {}
        }
        None
    }

    /// Gives the session what it was not given yet of output from `offset`.
    fn output(&mut self, offset: u64, mut bytes: Vec<u8>) {
        let heard = self.heard.unwrap_or(offset);
        let known = usize::try_from(heard.saturating_sub(offset)).unwrap_or(usize::MAX);
        let new = bytes.split_off(known.min(bytes.len()));
        if !new.is_empty() {
            self.heard = Some(offset + (known + new.len()) as u64);
            self.waiting.push_back(TerminalEvent::Output(new));
        }
    }

    /// No holder keeps that much. Someone else may answer in its place, and
    /// the app must not run out of memory for it.
    fn too_much(&self) -> Stop {
        warn!(id = %self.session.id, "a holder sent more than it can keep");
        Stop::Broken
    }

    /// The program's terminal took every input up to `seq`.
    fn written(&mut self, seq: u64) {
        while let Some(first) = self.unwritten.front()
            && first.seq <= seq
        {
            if let Some(sent) = self.unwritten.pop_front() {
                self.unwritten_cost -= input_cost(sent.bytes.len());
                if let Some(delivery) = sent.delivery {
                    delivery.finished();
                }
            }
        }
    }

    /// Reads what was typed while the connection was broken, for `away`.
    fn catch_up(&mut self, away: Duration) {
        while let Ok(input) = self.ends.inputs.try_recv() {
            if away <= SECRET {
                self.type_in(input);
                continue;
            }
            // Nobody knows when it was typed, or what reads it now.
            let (input, delivery) = input.split_delivery();
            match (input, delivery) {
                (TerminalInput::Secret(_) | TerminalInput::SecretBytes(_), delivery) => {
                    debug!(id = %self.session.id, "a password came too late");
                    if let Some(delivery) = delivery {
                        delivery.failed();
                    }
                }
                (input, None) => self.type_in(input),
                (input, Some(delivery)) => {
                    self.type_in(TerminalInput::Pending(Box::new(input), delivery));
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
        let secret = matches!(
            input,
            TerminalInput::Secret(_) | TerminalInput::SecretBytes(_)
        );
        let secret = secret.then(Moment::now);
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
                secret,
            };
            self.send_input(&sent);
            self.unwritten_cost += input_cost(sent.bytes.len());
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
        let broke = Moment::now();
        // What the session was not given yet stays in order before the rest.
        let all = self.painting.is_some()
            || std::mem::take(&mut self.asked)
            || self.ends.replays.has_changed().unwrap_or(false);
        self.ends.replays.mark_unchanged();
        let resume = if all { self.heard } else { self.offset };
        let mut ask = self.session.ask(self.size, resume, self.dial.shared());
        ask.all = all;
        let (link, attached) = connect(&*self.dial, &self.session, ask, &mut self.ends).await?;
        debug!(id = %self.session.id, resume = ?attached.resume, "connected again");
        self.link = link;
        if let Some(renewal) = &mut self.renewal {
            renewal.moved = true;
        }
        self.bulk = 0;
        self.back();
        self.begin(&attached);
        self.sent = self.sent.max(attached.input);
        // What it has already counts until it says that the program took it.
        for mut sent in std::mem::take(&mut self.unwritten) {
            if sent.seq > attached.input {
                if sent.secret.is_some_and(|came| came.age() > SECRET) {
                    // Its number is still used, or those after it would wait.
                    self.unwritten_cost -= sent.bytes.len();
                    (sent.bytes, sent.delivery) = (zeroize::Zeroizing::default(), None);
                }
                self.send_input(&sent);
            }
            self.unwritten.push_back(sent);
        }
        self.catch_up(broke.age());
        Ok(())
    }
}

/// Tries until a holder answers, there is none, or nobody waits any more.
async fn connect(
    dial: &dyn HolderDial,
    session: &HeldSession,
    ask: Attach,
    ends: &mut Ends,
) -> Result<(Link, Attached), Stop> {
    let id = session.id;
    let began = Instant::now();
    let until = began + dial.patience();
    let mut wait = FIRST_WAIT;
    let mut refusals = 0;
    let (mut wish, mut noted) = (ends.ending.clone(), false);
    loop {
        if ends.events.is_closed() && !ends.ended() {
            return Err(Stop::Left);
        }
        let opening = timeout(GREETING, async {
            let mut link = Link::open(dial, session).await?;
            link.queue(&Frame::Attach(ask.clone()));
            let attached = link.attached().await?;
            Ok::<_, HeldError>((link, attached))
        });
        tokio::pin!(opening);
        let opened = loop {
            tokio::select! {
                opened = &mut opening => break opened,
                // Before that nobody needs to know.
                () = tokio::time::sleep_until(began + SHORT), if !ends.away => {
                    ends.away = true;
                    let _ = ends.events.send(TerminalEvent::Away(true)).await;
                }
                // The app may be gone before this is over.
                Ok(()) = async { wish.wait_for(|ended| *ended).await.map(drop) }, if !noted => {
                    noted = true;
                    dial.closing(ends.preserving_recovery()).await;
                }
            }
        };
        refusals = match &opened {
            Ok(Err(HeldError::Refused)) => refusals + 1,
            _ => 0,
        };
        match opened {
            Ok(Ok(opened)) => return Ok(opened),
            Ok(Err(HeldError::Dial(DialError::Gone))) => return Err(Stop::Gone),
            Ok(Err(HeldError::Version)) => return Err(Stop::Broken),
            Ok(Err(error)) => debug!(%id, %error, "not connected yet"),
            Err(_) => debug!(%id, "no answer yet"),
        }
        if ends.ended() && dial.end_later_for(ends.preserving_recovery()).await {
            return Err(Stop::Later);
        }
        if refusals == REFUSALS || Instant::now() + wait > until {
            return Err(Stop::Broken);
        }
        if !ends.away && began.elapsed() >= SHORT {
            ends.away = true;
            // Nobody listening shows at the top of the loop.
            let _ = ends.events.send(TerminalEvent::Away(true)).await;
        }
        ends.pause(wait).await;
        wait = (wait * 2).min(SLOWEST);
    }
}

/// Whoever showed the session let go of it without ending it. One that ends it
/// and lets go at once can do both after the loop looked for an end and before
/// it looks here: that is an end, which its next turn sees.
async fn left(events: &mpsc::Sender<TerminalEvent>, ending: &watch::Receiver<bool>) {
    events.closed().await;
    if *ending.borrow() {
        std::future::pending::<()>().await;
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

#[cfg(test)]
mod tests {
    use super::*;

    struct Nowhere;

    struct Orphaned {
        cleared: std::sync::atomic::AtomicBool,
    }

    impl HolderDial for Orphaned {
        fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
            Box::pin(std::future::ready(Err(DialError::Gone)))
        }
        fn patience(&self) -> Duration {
            Duration::ZERO
        }
        fn nonce(&self) -> Result<Nonce, DialError> {
            Err(DialError::Gone)
        }
        fn orphan(&self) -> BoxFuture<'_, Result<Option<u32>, String>> {
            Box::pin(std::future::ready(Ok(Some(4711))))
        }
        fn clear(&self) -> BoxFuture<'_, ()> {
            self.cleared
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::ready(()))
        }
    }

    impl crate::ports::KeptShells for Orphaned {
        fn list(&self) -> Result<Vec<crate::ports::KeptSession>, String> {
            Ok(if self.cleared.load(std::sync::atomic::Ordering::SeqCst) {
                vec![]
            } else {
                vec![crate::ports::KeptSession {
                    id: tauminus_domain::SessionId::new(4711),
                    state: crate::ports::KeptState::Orphaned { pid: Some(4711) },
                }]
            })
        }
        fn attach(
            &self,
            _: tauminus_domain::SessionId,
        ) -> Result<(crate::ports::HeldNote, TerminalSize, TerminalStream), String> {
            unreachable!("the orphan has no holder to attach to")
        }
        fn forget(&self, _: tauminus_domain::SessionId) {
            self.cleared
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        fn set_looks(&self, _: &Looks) {}
        fn release(&self) -> Result<Upgrade, String> {
            unreachable!("no holder is upgraded")
        }
    }

    struct NoNewShell;
    impl crate::ports::PtyLauncher for NoNewShell {
        fn launch(
            &self,
            _: &tauminus_domain::LocalShell,
            _: TerminalSize,
        ) -> Result<TerminalStream, crate::ports::LaunchError> {
            unreachable!("restoring an orphan must not start a replacement shell")
        }
    }

    struct WarningView;
    impl crate::ports::OutputSink for WarningView {
        fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
            Ok(())
        }
        fn send_exit(&self, _: Option<u32>) {}
        fn send_screen(&self, _: u64, snapshot: crate::ScreenSnapshot) -> bool {
            assert!(snapshot.contents.contains("4711"));
            true
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_connected_holder_lost_without_a_view_keeps_its_record_until_confirmed() {
        for restarts in [0, 2] {
            for close in [false, true] {
                let record = Arc::new(Orphaned {
                    cleared: std::sync::atomic::AtomicBool::new(false),
                });
                let dial: Arc<dyn HolderDial> = record.clone();
                let (stream, ends) = ends(&dial);
                let mut sessions = Arc::new(crate::SessionManager::new(
                    crate::session::SessionConfig::default(),
                ));
                let slot = sessions
                    .reserve_as(tauminus_domain::SessionId::new(4711))
                    .unwrap();
                let id = slot.id();
                sessions.attach_kept(slot, stream, tauminus_domain::SessionMeta::local(), None);
                let leaving = tokio::spawn(async move {
                    ends.leave(dial.as_ref(), VecDeque::new(), &Stop::Gone)
                        .await;
                });
                timeout(Duration::from_secs(5), leaving)
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    !record.cleared.load(std::sync::atomic::Ordering::SeqCst),
                    "consuming a loss without a view is not display confirmation"
                );
                sessions.close_preserving_recovery(id).await.unwrap();
                assert!(!record.cleared.load(std::sync::atomic::Ordering::SeqCst));
                timeout(Duration::from_secs(5), async {
                    while sessions.open_count() != 0 {
                        tokio::time::sleep(Duration::from_millis(1)).await;
                    }
                })
                .await
                .unwrap();
                for _ in 0..restarts {
                    drop(sessions);
                    sessions = Arc::new(crate::SessionManager::new(
                        crate::session::SessionConfig::default(),
                    ));
                    let shells =
                        crate::LocalShells::new(Arc::new(NoNewShell), Arc::clone(&sessions));
                    let kept: Arc<dyn crate::ports::KeptShells> = record.clone();
                    assert!(shells.restore(&kept, None));
                    assert!(!record.cleared.load(std::sync::atomic::Ordering::SeqCst));
                    assert_eq!(
                        sessions.list().iter().map(|one| one.id).collect::<Vec<_>>(),
                        [id]
                    );
                }
                sessions.close_preserving_recovery(id).await.unwrap();
                assert_eq!(sessions.list().len(), 1);
                assert!(!record.cleared.load(std::sync::atomic::Ordering::SeqCst));
                if close {
                    sessions.close_and_wait(id).await.unwrap();
                } else {
                    let attached = sessions.attach_view(id, WarningView).await.unwrap();
                    assert!(attached.recovery);
                    assert!(!record.cleared.load(std::sync::atomic::Ordering::SeqCst));
                    sessions.confirm_display(id, attached.view).await.unwrap();
                }
                assert!(record.cleared.load(std::sync::atomic::Ordering::SeqCst));
            }
        }
    }

    struct Refusing {
        /// What discovery finds of its program.
        survivor: Option<u32>,
        cleared: std::sync::atomic::AtomicBool,
        end_later: std::sync::atomic::AtomicUsize,
        orphaned: tokio::sync::Notify,
    }

    impl HolderDial for Refusing {
        fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
            Box::pin(std::future::ready(Err(DialError::Gone)))
        }
        fn patience(&self) -> Duration {
            Duration::ZERO
        }
        fn nonce(&self) -> Result<Nonce, DialError> {
            Err(DialError::Gone)
        }
        fn orphan(&self) -> BoxFuture<'_, Result<Option<u32>, String>> {
            self.orphaned.notify_one();
            Box::pin(async {
                // The close comes while this is on its way.
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(self.survivor)
            })
        }
        fn end_later(&self) -> BoxFuture<'_, bool> {
            self.end_later
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::ready(false))
        }
        fn clear(&self) -> BoxFuture<'_, ()> {
            self.cleared
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::ready(()))
        }
    }

    impl crate::ports::KeptShells for Refusing {
        fn list(&self) -> Result<Vec<crate::ports::KeptSession>, String> {
            Ok(if self.cleared.load(std::sync::atomic::Ordering::SeqCst) {
                vec![]
            } else {
                vec![crate::ports::KeptSession {
                    id: tauminus_domain::SessionId::new(4711),
                    state: crate::ports::KeptState::Orphaned { pid: Some(4711) },
                }]
            })
        }
        fn attach(
            &self,
            _: tauminus_domain::SessionId,
        ) -> Result<(crate::ports::HeldNote, TerminalSize, TerminalStream), String> {
            unreachable!("the orphan has no holder to attach to")
        }
        fn forget(&self, _: tauminus_domain::SessionId) {
            self.cleared
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        fn set_looks(&self, _: &Looks) {}
        fn release(&self) -> Result<Upgrade, String> {
            unreachable!("no holder is upgraded")
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_automatic_close_during_the_survivor_check_keeps_the_warning() {
        struct Quiet;
        impl crate::ports::OutputSink for Quiet {
            fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
                Ok(())
            }
            fn send_exit(&self, _: Option<u32>) {}
            fn send_screen(&self, _: u64, _: crate::ScreenSnapshot) -> bool {
                true
            }
        }
        for attached in [false, true] {
            let record = Arc::new(Refusing {
                survivor: Some(4711),
                cleared: std::sync::atomic::AtomicBool::new(false),
                end_later: std::sync::atomic::AtomicUsize::new(0),
                orphaned: tokio::sync::Notify::new(),
            });
            let dial: Arc<dyn HolderDial> = record.clone();
            let (stream, ends) = ends(&dial);
            let sessions = Arc::new(crate::SessionManager::new(
                crate::session::SessionConfig::default(),
            ));
            let slot = sessions
                .reserve_as(tauminus_domain::SessionId::new(4711))
                .unwrap();
            let id = slot.id();
            sessions.attach_kept(slot, stream, tauminus_domain::SessionMeta::local(), None);
            if attached {
                sessions.attach_view(id, Quiet).await.unwrap();
            }
            let leaving = tokio::spawn(async move {
                ends.leave(dial.as_ref(), VecDeque::new(), &Stop::Gone)
                    .await;
            });
            record.orphaned.notified().await;
            sessions.close_preserving_recovery(id).await.unwrap();
            tokio::task::yield_now().await;
            timeout(Duration::from_secs(5), leaving)
                .await
                .unwrap()
                .unwrap();
            timeout(Duration::from_secs(5), async {
                while sessions.open_count() != 0 {
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .unwrap();
            assert_eq!(
                record.end_later.load(std::sync::atomic::Ordering::SeqCst),
                0,
                "attached: {attached}"
            );
            assert!(
                !record.cleared.load(std::sync::atomic::Ordering::SeqCst),
                "attached: {attached}"
            );
            let attached_view = sessions.attach_view(id, WarningView).await.unwrap();
            assert!(attached_view.recovery, "attached: {attached}");
            drop(sessions);

            let sessions = Arc::new(crate::SessionManager::new(
                crate::session::SessionConfig::default(),
            ));
            let shells = crate::LocalShells::new(Arc::new(NoNewShell), Arc::clone(&sessions));
            let kept: Arc<dyn crate::ports::KeptShells> = record;
            assert!(shells.restore(&kept, None), "attached: {attached}");
            assert!(!kept.list().unwrap().is_empty(), "attached: {attached}");
            assert_eq!(
                sessions.list().iter().map(|one| one.id).collect::<Vec<_>>(),
                [id],
                "attached: {attached}"
            );
        }
    }

    /// With no survivor there is nothing to warn of, now or at the next start.
    #[tokio::test(start_paused = true)]
    async fn an_automatic_close_without_a_survivor_leaves_no_record() {
        let record = Arc::new(Refusing {
            survivor: None,
            cleared: std::sync::atomic::AtomicBool::new(false),
            end_later: std::sync::atomic::AtomicUsize::new(0),
            orphaned: tokio::sync::Notify::new(),
        });
        let dial: Arc<dyn HolderDial> = record.clone();
        let (mut stream, ends) = ends(&dial);
        let leaving = tokio::spawn(async move {
            ends.leave(dial.as_ref(), VecDeque::new(), &Stop::Gone)
                .await;
        });
        record.orphaned.notified().await;
        stream.terminator.close(true);
        assert!(matches!(
            stream.events.recv().await,
            Some(TerminalEvent::Closed)
        ));
        drop(stream);
        leaving.await.unwrap();
        assert!(record.cleared.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(
            record.end_later.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_restored_local_loss_with_an_inconclusive_lookup_reports_its_warning() {
        struct Uncertain;
        impl HolderDial for Uncertain {
            fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
                Box::pin(async { Err(DialError::Gone) })
            }
            fn patience(&self) -> Duration {
                Duration::ZERO
            }
            fn nonce(&self) -> Result<Nonce, DialError> {
                Err(DialError::Gone)
            }
            fn orphan(&self) -> BoxFuture<'_, Result<Option<u32>, String>> {
                Box::pin(async { Err("the record cannot be read".into()) })
            }
        }
        struct Warning(Arc<std::sync::Mutex<Option<String>>>);
        impl crate::ports::OutputSink for Warning {
            fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), crate::ports::SinkClosed> {
                Ok(())
            }
            fn send_exit(&self, _: Option<u32>) {}
            fn send_screen(&self, _: u64, _: crate::ScreenSnapshot) -> bool {
                true
            }
            fn send_recovery_lost(&self, warning: &str) {
                *self.0.lock().unwrap() = Some(warning.to_owned());
            }
        }
        let dial: Arc<dyn HolderDial> = Arc::new(Uncertain);
        let (stream, ends) = ends(&dial);
        let sessions = crate::SessionManager::new(crate::SessionConfig::default());
        let slot = sessions.reserve().unwrap();
        let id = slot.id();
        sessions.attach_kept(slot, stream, tauminus_domain::SessionMeta::local(), None);
        ends.leave(&*dial, VecDeque::new(), &Stop::Gone).await;
        timeout(Duration::from_secs(5), async {
            while sessions.list().first().is_none_or(|one| one.end.is_none()) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let warning = Arc::new(std::sync::Mutex::new(None));
        let attached = sessions
            .attach_view(id, Warning(Arc::clone(&warning)))
            .await
            .unwrap();
        assert!(attached.recovery);
        let words = warning.lock().unwrap();
        let words = words.as_deref().expect("generated uncertainty warning");
        assert!(words.contains("may still run"));
        assert!(!words.contains("(process "));
    }

    #[tokio::test(start_paused = true)]
    async fn closing_during_loss_retires_the_record_transferred_by_the_pump() {
        let record = Arc::new(Orphaned {
            cleared: std::sync::atomic::AtomicBool::new(false),
        });
        let dial: Arc<dyn HolderDial> = record.clone();
        let (stream, ends) = ends(&dial);
        *ends.recovery.lock().unwrap() = Some(orphan_words(Some(4711)));
        let sessions = Arc::new(crate::SessionManager::new(
            crate::session::SessionConfig::default(),
        ));
        let slot = sessions.reserve().unwrap();
        let id = slot.id();
        sessions.attach_kept(slot, stream, tauminus_domain::SessionMeta::local(), None);
        let closing = {
            let sessions = Arc::clone(&sessions);
            tokio::spawn(async move { sessions.close_and_wait(id).await })
        };
        timeout(Duration::from_secs(5), async {
            while sessions.open_count() != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        ends.events.send(TerminalEvent::Lost).await.unwrap();
        timeout(Duration::from_secs(5), closing)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(
            record.cleared.load(std::sync::atomic::Ordering::SeqCst),
            "explicit close must also confirm a record transferred during the close"
        );
        assert_eq!(sessions.list().len(), 0);
    }

    struct Watching {
        io: bool,
        ending: std::sync::atomic::AtomicUsize,
        end_later: std::sync::atomic::AtomicUsize,
    }

    impl HolderDial for Watching {
        fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
            if self.io {
                Box::pin(std::future::ready(Err(DialError::Io(io::Error::other(
                    "the host is down",
                )))))
            } else {
                Box::pin(std::future::pending())
            }
        }

        fn patience(&self) -> Duration {
            Duration::ZERO
        }

        fn nonce(&self) -> Result<Nonce, DialError> {
            Err(DialError::Gone)
        }

        fn ending(&self) -> BoxFuture<'_, ()> {
            self.ending
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::ready(()))
        }

        fn end_later(&self) -> BoxFuture<'_, bool> {
            self.end_later
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(std::future::ready(false))
        }
    }

    fn watching_session() -> HeldSession {
        HeldSession {
            id: HeldId::from_bytes([9; 16]),
            secret: Secret::from_bytes([0; 32]),
            size: None,
            client: [0; 16],
            profile: None,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_automatic_close_while_connecting_does_not_mark_the_session_ending() {
        let record = Arc::new(Watching {
            io: false,
            ending: std::sync::atomic::AtomicUsize::new(0),
            end_later: std::sync::atomic::AtomicUsize::new(0),
        });
        let dial: Arc<dyn HolderDial> = record.clone();
        let (stream, mut ends) = ends(&dial);
        stream.terminator.close(true);
        let session = watching_session();
        let ask = session.ask(None, None, false);
        let _ = timeout(
            Duration::from_millis(50),
            connect(&*dial, &session, ask, &mut ends),
        )
        .await;
        assert_eq!(record.ending.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_automatic_close_with_a_dial_error_does_not_request_an_ending() {
        let record = Arc::new(Watching {
            io: true,
            ending: std::sync::atomic::AtomicUsize::new(0),
            end_later: std::sync::atomic::AtomicUsize::new(0),
        });
        let dial: Arc<dyn HolderDial> = record.clone();
        let (stream, mut ends) = ends(&dial);
        stream.terminator.close(true);
        let session = watching_session();
        let ask = session.ask(None, None, false);
        let _ = connect(&*dial, &session, ask, &mut ends).await;
        assert_eq!(record.ending.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(
            record.end_later.load(std::sync::atomic::Ordering::SeqCst),
            0
        );
    }

    impl HolderDial for Nowhere {
        fn dial(&self) -> BoxFuture<'_, Result<Dialled, DialError>> {
            Box::pin(std::future::ready(Err(DialError::Gone)))
        }

        fn patience(&self) -> Duration {
            Duration::ZERO
        }

        fn nonce(&self) -> Result<Nonce, DialError> {
            Err(DialError::Gone)
        }
    }

    /// The loop looks for an end first and for a view that let go last. Both
    /// can happen between the two looks.
    #[tokio::test(start_paused = true)]
    async fn a_session_ended_and_let_go_at_once_is_ended_and_not_left() {
        let dial: Arc<dyn HolderDial> = Arc::new(Nowhere);
        let look = Duration::from_secs(1);

        let (stream, ends) = ends(&dial);
        stream.terminator.terminate();
        drop(stream);
        assert!(
            timeout(look, left(&ends.events, &ends.ending))
                .await
                .is_err()
        );
        assert!(ends.ended());

        let (stream, ends) = super::ends(&dial);
        drop(stream);
        assert!(
            timeout(look, left(&ends.events, &ends.ending))
                .await
                .is_ok()
        );
        assert!(!ends.ended());
    }
}

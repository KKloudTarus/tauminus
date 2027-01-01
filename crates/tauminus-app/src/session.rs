// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet};
use std::hash::BuildHasher as _;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use tauminus_domain::agent_gate::Refusal;
use tauminus_domain::agent_launch::AgentCli;
use tauminus_domain::osc_status::QUERY_ANSWER;
use tauminus_domain::{
    FlowControl, FlowSignal, OutputBatcher, PROMPT_TAIL, ProjectId, SessionId, SessionMeta,
    TerminalSize, Wants, Watermarks, at_secret_prompt,
};
use thiserror::Error;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::sync::{Notify, broadcast, mpsc, watch};
use tokio::time::Instant;
use tracing::{debug, warn};

use crate::pane_status::PaneStatus;
use crate::ports::{
    Foreground, InputDelivery, LaunchError, OutputSink, OutputTap, ReaderHold, Repaint, Secret,
    TerminalEvent, TerminalInput, TerminalStream, Terminator, Told, TransferAnswer, TransferHost,
};
use crate::question::Shown;

/// Limits and timings for terminal sessions.
#[derive(Debug, Clone, Copy)]
pub struct SessionConfig {
    /// Batch size that is sent without waiting for the flush interval.
    pub flush_bytes: usize,
    /// Under sustained output, the longest time bytes wait in the batcher.
    /// Output after a quiet period is sent at once.
    pub flush_interval: Duration,
    pub watermarks: Watermarks,
    /// How long a closed session waits for its stream to report an exit.
    pub close_grace: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            flush_bytes: 64 * 1024,
            flush_interval: Duration::from_millis(8),
            watermarks: Watermarks::default(),
            close_grace: Duration::from_secs(2),
        }
    }
}

#[derive(Debug, Error)]
pub enum SessionError {
    #[error("{0} does not exist or has ended")]
    NotFound(SessionId),
    #[error("{0} is already here")]
    Here(SessionId),
    #[error("failed to start session")]
    Launch(#[source] LaunchError),
    #[error("a file transfer runs in this session: Ctrl+C cancels it")]
    Transferring,
    #[error("this device is watching the session")]
    Watching,
    #[error("the current controller still has input in flight")]
    ControlBusy,
    #[error("control of this session changed; check the current controller and try again")]
    ControlChanged,
    #[error("the live screen exceeds the checkpoint model's capacity")]
    ScreenCheckpointUnavailable,
    #[error("another view shows this session now")]
    ViewReplaced,
    #[error("{0}")]
    RecoveryRecord(String),
    #[error("Its unread recovery warning is kept and shows again after Tauminus restarts")]
    RecoveryKept,
}

/// Host-issued proof of one control grant. A relay retains this on the
/// authenticated connection. Taking control issues a new grant even when a
/// former controller returns, so its earlier grant cannot send again.
#[derive(Clone, Debug)]
pub struct SessionLease(Arc<Option<DeviceView>>);

#[derive(Debug)]
struct DeviceView {
    connection: u64,
    open: Arc<Mutex<bool>>,
}

#[derive(Clone, Copy)]
enum InputSource<'a> {
    Desktop,
    Peer(Option<&'a SessionLease>),
}

impl InputSource<'_> {
    /// A device's live view and transport grant stay locked through its effect.
    /// Acquire them before the session registry or controller, never across an await.
    fn with_access<T>(
        self,
        id: SessionId,
        authority: Option<&Arc<dyn DeviceAuthorizer>>,
        effect: impl FnOnce() -> T,
    ) -> Option<T> {
        let view = match self {
            Self::Desktop => None,
            Self::Peer(lease) => lease?.0.as_ref().as_ref(),
        };
        let Some(view) = view else {
            return Some(effect());
        };
        let open = lock(&view.open);
        if !*open {
            return None;
        }
        let mut effect = Some(effect);
        let mut result = None;
        authority?.with_access(view.connection, id, &mut |access| {
            if access == DeviceAccess::MayTakeControl
                && let Some(effect) = effect.take()
            {
                result = Some(effect());
            }
        });
        result
    }
}

/// The longest [`SessionManager::close_and_wait`] waits for the pump.
const RELEASE_WAIT: Duration = Duration::from_secs(10);

/// How long the pump of an agent's session holds its first output for the
/// screen model's tap, so the model sees the stream from its first byte, the
/// full redraw of an attach included. A session whose tap never comes shows
/// its output after this and the model starts mid-stream, as before.
pub(crate) const AGENT_TAP_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub struct SessionSlot {
    size: TerminalSize,
    id: SessionId,
}

impl SessionSlot {
    fn into_parts(self) -> (SessionId, TerminalSize) {
        (self.id, self.size)
    }

    /// The id the session of this slot gets.
    pub fn id(&self) -> SessionId {
        self.id
    }

    /// Records the dimensions used when starting this stream.
    #[must_use]
    pub fn with_size(mut self, size: TerminalSize) -> Self {
        self.size = size;
        self
    }
}

/// Runs terminal sessions: routes input and resizes to their streams, and
/// output to their sinks, with batching and flow control.
///
/// The manager does not know how a stream was started. Use cases such as
/// [`crate::LocalShells`] start a stream and [`attach`](Self::attach) it.
///
/// A session outlives its view. When the view's channel closes or its page
/// goes, the pump keeps reading the stream into the screen model with nobody
/// watching, and [`attach_view`](Self::attach_view) gives a later view a
/// checkpoint and then what follows it. A stream that ends unwatched keeps
/// its last screen and exit code until a view asks or the session is closed.
///
/// Shared state:
/// - `sessions` maps ids to live sessions under a `std` mutex. The lock is held
///   only to insert, look up, or remove an entry, never across an `.await`.
/// - Each session's [`SessionControl`] is shared between the manager and the
///   pump through atomics and `Notify`.
///
/// Each pump task owns its batcher and flow control state, so they need no
/// lock.
#[derive(Debug)]
pub struct SessionManager {
    config: SessionConfig,
    /// Every id of this run, so that none is taken up a second time.
    used: Mutex<HashSet<SessionId>>,
    sessions: Arc<Mutex<HashMap<SessionId, SessionEntry>>>,
    /// Sessions whose stream ended and whose view may still ask how. Taken
    /// after `sessions`.
    ended: Arc<Mutex<EndedSessions>>,
    /// Sessions being closed, until the pump hands the outcome to `ended`.
    closing: Arc<Mutex<HashMap<SessionId, Arc<Closing>>>>,
    /// Counts the pages the app's view has loaded: see [`Self::page_gone`].
    /// Changed under the `sessions` lock.
    page: AtomicU64,
    /// Where file transfers ask and keep files; none, and output is shown
    /// as it is.
    transfers: std::sync::OnceLock<Arc<dyn TransferHost>>,
    /// Shared with each pump, which reports the end of its session.
    device_authorizer: Arc<std::sync::OnceLock<Arc<dyn DeviceAuthorizer>>>,
    /// Makes each session's [`TapKind::Outputs`] tap as it attaches.
    outputs: std::sync::OnceLock<Arc<dyn TapMaker>>,
    /// Claims each local session's pane as it attaches, and feeds the
    /// passive observer from the panes it owns (ADR 0051).
    observer: std::sync::OnceLock<Arc<crate::observer::feed::Feed>>,
}

/// Makes a tap for each session as it attaches, so the tap hears the
/// session from its first byte.
pub trait TapMaker: Send + Sync + std::fmt::Debug + 'static {
    /// The tap for `session`, or none. Called once, before its pump starts.
    fn tap(&self, session: SessionId, meta: &SessionMeta) -> Option<Arc<dyn OutputTap>>;
}

#[derive(Debug)]
struct SessionEntry {
    views: mpsc::Sender<ViewRequest>,
    control_revision: u32,
    local_generation: Arc<()>,
    input: mpsc::Sender<TerminalInput>,
    control: Arc<SessionControl>,
    meta: SessionMeta,
    project: SessionProject,
    /// The pump owns the terminator; this only reads what runs in front of
    /// the shell, and never keeps a session's stream from ending.
    terminator: Weak<dyn Terminator>,
}

impl SessionEntry {
    /// [`SessionManager::picture_pending`], against this session's `screen`.
    fn picture_pending(&self, screen: &screen::ScreenHistory) -> bool {
        screen.painting()
            || self
                .terminator
                .upgrade()
                .is_some_and(|terminator| terminator.unpainted())
    }
}

impl std::fmt::Debug for Closing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Closing")
            .field("explicit", &self.explicit.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

/// One close whose pump has not registered the outcome yet.
struct Closing {
    control: Arc<SessionControl>,
    terminator: Option<Arc<dyn Terminator>>,
    /// An explicit close took over or queued its intent.
    explicit: AtomicBool,
    /// Explicit close calls already waiting to finish it.
    explicit_waiters: AtomicUsize,
    /// Serializes what the waiters do with the ended record.
    finish: tokio::sync::Mutex<()>,
}

impl Closing {
    fn new(
        control: Arc<SessionControl>,
        terminator: Option<Arc<dyn Terminator>>,
        explicit: bool,
    ) -> Self {
        Self {
            control,
            terminator,
            explicit: AtomicBool::new(explicit),
            explicit_waiters: AtomicUsize::new(0),
            finish: tokio::sync::Mutex::new(()),
        }
    }
}

#[derive(Debug)]
enum SessionProject {
    AwaitingTab(watch::Sender<Option<ProjectId>>),
    Known(Option<ProjectId>),
}

impl SessionProject {
    fn new(meta: &SessionMeta, kept: bool) -> Self {
        use tauminus_domain::SessionKind;

        if !meta.agent
            && ((kept && meta.kind == SessionKind::Local)
                || (meta.kind == SessionKind::Ssh && meta.host.is_some()))
        {
            Self::AwaitingTab(watch::channel(None).0)
        } else {
            Self::Known(None)
        }
    }
}

/// A managed desktop send may wait for the agent gate after it reserves space.
pub(crate) struct DesktopInputPermit {
    permit: mpsc::OwnedPermit<TerminalInput>,
    generation: Arc<()>,
    /// The pane's observer feed, read with the permit so the text is
    /// scanned outside the registry's lock.
    observed: Option<Arc<crate::observer::feed::PaneFeed>>,
}

#[derive(Debug, Default)]
struct ControllerState {
    holder: Option<SessionLease>,
    closed: bool,
}

impl ControllerState {
    fn allows(&self, source: InputSource<'_>) -> bool {
        !self.closed
            && match (&self.holder, source) {
                (None, InputSource::Desktop) => true,
                (Some(current), InputSource::Peer(Some(grant))) => {
                    Arc::ptr_eq(&current.0, &grant.0)
                }
                _ => false,
            }
    }
}

impl SessionEntry {
    fn check_controller(&self, source: InputSource<'_>) -> Result<(), SessionError> {
        if lock(&self.control.controller).allows(source) {
            Ok(())
        } else {
            Err(SessionError::Watching)
        }
    }
}

impl Drop for SessionEntry {
    fn drop(&mut self) {
        lock(&self.control.controller).closed = true;
    }
}

#[derive(Debug, Default)]
struct DesktopControl {
    grid: TerminalSize,
    observer: Option<watch::Sender<(bool, u32, TerminalSize)>>,
}

/// Signals from the manager to one session's pump.
#[derive(Debug, Default)]
struct SessionControl {
    controller: Mutex<ControllerState>,
    desktop: Mutex<DesktopControl>,
    screen: Mutex<screen::ScreenHistory>,
    /// Created on first device attach; existing desktop sessions need no output queue.
    device_output: std::sync::OnceLock<broadcast::Sender<Arc<[u8]>>>,
    /// Managed input queued or in flight at the physical writer.
    pending_writes: Arc<AtomicUsize>,
    /// The pump has ended.
    released: AtomicBool,
    released_wake: Notify,
    /// Acknowledged bytes not yet applied by the pump. A flood of small acks
    /// costs one wake-up.
    acks: Mutex<Acks>,
    acked: Notify,
    /// The number of the last view made for the session.
    last_view: AtomicU32,
    /// Views up to this number are gone, whether or not their channel says so.
    views_gone: AtomicU32,
    view_gone: Notify,
    /// A line was sent since the pump last checked for a submission.
    line_sent: AtomicBool,
    /// The session's host cannot be reached for now.
    away: AtomicBool,
    closed: Notify,
    /// The app ends after this close, so the session gets [`RELEASE_WAIT`]
    /// and not the close grace: nobody would see to it later.
    last_wait: AtomicBool,
    /// This close is an automatic replacement that preserves an unread
    /// recovery warning.
    preserve_recovery: AtomicBool,
    /// The close began as an automatic one; an explicit takeover still waits
    /// for its outcome instead of reporting an ordinary end.
    automatic_close: AtomicBool,
    /// The agent slot of the taps was set: the pump of an agent's session
    /// stops holding its output.
    agent_tap_set: Notify,
    /// A recording and an agent screen model listening to the output.
    tap: TapSlot,
    /// The passive observer's feed, when it owns the pane. Set at attach.
    observed: Option<Arc<crate::observer::feed::PaneFeed>>,
    /// What the program reported with OSC 7501; the feed's, for an observed
    /// pane.
    status: Arc<PaneStatus>,
    /// Bytes of output the session has shown.
    received: AtomicU64,
    /// How much of `received` the screen has. Changed under its lock.
    drawn: AtomicU64,
    /// The last of it: the prompt a password fill looks for.
    recent: Mutex<Recent>,
    /// `received` when a password was last filled. 0 at first, which no
    /// fill sees: a fill needs a prompt, so output.
    filled_at: AtomicU64,
    /// The user's answer to an offer, and the offer's number, for the pump.
    transfer_answer: Mutex<Option<(u64, TransferAnswer)>>,
    transfer_answered: Notify,
    /// The number of the offer waiting or being received, set by the
    /// pump; a cancel names the one it was asked for, so one asked as a
    /// transfer ends never stops the next.
    transfer_offer: AtomicU64,
    /// What the waiting offer asks, as `wants_code`; 0 when none waits.
    transfer_waiting: AtomicU8,
    transfer_cancel_offer: AtomicU64,
    transfer_cancel: Notify,
    /// The writer task took what was queued for the host: a send goes on.
    transfer_drained: Arc<Notify>,
    /// Writes that went to the stream: after a transfer stops, a key
    /// typed means what comes next is the shell's.
    inputs: Arc<AtomicU64>,
}

/// Output one turn of the pump takes at most, past its last event.
const MAX_BURST: usize = 64 * 1024;
/// What each event counts for in a turn besides its bytes: many small ones
/// take their time too.
const MIN_BURST_STEP: usize = 256;

/// Keys a shell takes as the end of a line: Enter, Ctrl+J and Ctrl+O.
const SUBMITS: [u8; 3] = [b'\r', b'\n', 0x0f];

/// Output a session keeps, from its end.
pub const RECENT_OUTPUT: usize = 16 * 1024;

/// Screen changes can consume space without producing any terminal bytes.
const MAX_DESKTOP_MARKS: usize = 256;

/// The last [`RECENT_OUTPUT`] bytes of output, as a ring: a chunk costs
/// O(min(chunk, `RECENT_OUTPUT`)) and moves nothing already kept.
#[derive(Debug, Default)]
struct Recent {
    /// Held under the output lock so a transfer and the first automatic write
    /// cannot both take ownership of the terminal.
    transferring: bool,
    buf: Vec<u8>,
    /// Where the oldest byte is, once `buf` is full.
    start: usize,
    /// How many bytes had come when the screen last changed by other than
    /// them: a resize or a holder's picture.
    redrawn: Option<u64>,
    /// How many bytes had come when a holder's picture last showed a screen
    /// the output did not draw, and the text before the cursor on its row.
    pictured: Option<(u64, Vec<u8>)>,
}

impl Recent {
    fn push(&mut self, chunk: &[u8]) {
        if chunk.len() >= RECENT_OUTPUT {
            self.buf.clear();
            self.buf
                .extend_from_slice(&chunk[chunk.len() - RECENT_OUTPUT..]);
            self.start = 0;
            return;
        }
        if self.buf.capacity() == 0 {
            self.buf.reserve_exact(RECENT_OUTPUT);
        }
        let fill = (RECENT_OUTPUT - self.buf.len()).min(chunk.len());
        self.buf.extend_from_slice(&chunk[..fill]);
        let mut rest = &chunk[fill..];
        // At most twice: up to the end, then from the front.
        while !rest.is_empty() {
            let n = (RECENT_OUTPUT - self.start).min(rest.len());
            self.buf[self.start..self.start + n].copy_from_slice(&rest[..n]);
            self.start = (self.start + n) % RECENT_OUTPUT;
            rest = &rest[n..];
        }
    }

    fn moved_on(&self, received: u64, seen: u64) -> bool {
        const MARK: &[u8] = b"\x1b]133;A";
        if self.pictured_since(seen) {
            return true;
        }
        let Some(gap) = received.checked_sub(seen).filter(|gap| *gap > 0) else {
            return false;
        };
        let Ok(gap) = usize::try_from(gap) else {
            return true;
        };
        if gap > RECENT_OUTPUT {
            return true;
        }
        // A mark that began before `seen` and ends after it counts too.
        let reach = usize::try_from(received)
            .unwrap_or(usize::MAX)
            .min(gap + MARK.len() - 1);
        let after = self.last(reach);
        after[after.len() - gap..].contains(&b'\n')
            || after.windows(MARK.len()).any(|window| window == MARK)
    }

    /// Since the view accepted a completion, only display modes may
    /// change. On a peer write the source may also have echoed all or a
    /// prefix of the suffix it already received. The console host shipped on
    /// Windows writes such an echo between cursor positions (#1181), so a
    /// position passes where the echo so far leaves the cursor, and nowhere
    /// else: not another row but by wrapping, not after a scroll. Once output
    /// is lost to the ring or the screen was redrawn, the cursor is known
    /// only from a position in what is kept ([`EchoCursor::anchored`]). After a
    /// holder's picture of another screen nothing passes.
    fn still_completing(
        &self,
        received: u64,
        seen: u64,
        mut echo: &[u8],
        size: TerminalSize,
    ) -> bool {
        let gap = received.saturating_sub(seen);
        if gap > self.buf.len() as u64 || self.pictured_since(seen) {
            return false;
        }
        let gap = usize::try_from(gap).unwrap_or(self.buf.len());
        let kept = self.last(self.buf.len());
        let (before, bytes) = kept.split_at(kept.len() - gap);
        // Followed only when a position is there to check.
        let cursor = bytes.contains(&b'H').then(|| {
            let lost = received.saturating_sub(self.buf.len() as u64);
            if lost == 0 && self.redrawn.is_none() {
                return Some(EchoCursor::at(before, size));
            }
            let from = self.redrawn.unwrap_or(0).saturating_sub(lost);
            let from = usize::try_from(from).unwrap_or(usize::MAX);
            EchoCursor::anchored(before.get(from..)?, size)
        });
        let mut cursor = cursor.flatten();
        let mut rest = bytes;
        while let Some((&byte, next)) = rest.split_first() {
            if let Some(csi) = rest.strip_prefix(b"\x1b[") {
                let Some(end) = csi.iter().position(|b| (0x40..=0x7e).contains(b)) else {
                    return false;
                };
                let (params, command) = csi.split_at(end);
                let appearance = command[0] == b'm'
                    && params
                        .iter()
                        .all(|b| b.is_ascii_digit() || matches!(b, b';' | b':'));
                let mode = matches!(command[0], b'h' | b'l') && matches!(params, b"?25" | b"?2004");
                let position = command[0] == b'H'
                    && cursor
                        .as_mut()
                        .is_some_and(|cursor| cursor.position(&rest[..end + 3]));
                if !appearance && !mode && !position {
                    return false;
                }
                rest = &command[1..];
            } else if !byte.is_ascii_control() && echo.first() == Some(&byte) {
                if cursor.as_mut().is_some_and(|cursor| !cursor.echoed(byte)) {
                    return false;
                }
                echo = &echo[1..];
                rest = next;
            } else {
                return false;
            }
        }
        true
    }

    /// Whether a picture replaced the screen after the view parsed `seen`
    /// bytes. A picture adds none, so one that came just before the view
    /// asked counts too.
    fn pictured_since(&self, seen: u64) -> bool {
        self.pictured.as_ref().is_some_and(|&(at, _)| at >= seen)
    }

    /// The last `n` bytes, from which the line the screen ends on is read.
    /// After a picture that is its cursor's row, then the output since.
    /// O(n).
    fn prompt_tail(&self, received: u64, n: usize) -> Vec<u8> {
        let Some((at, line)) = &self.pictured else {
            return self.last(n);
        };
        match usize::try_from(received.saturating_sub(*at)) {
            Ok(since) if since < n && since <= self.buf.len() => {
                let mut out = line.clone();
                out.extend_from_slice(&self.last(since));
                out.split_off(out.len().saturating_sub(n))
            }
            _ => self.last(n),
        }
    }

    /// The last `n` bytes, oldest first. O(n).
    fn last(&self, n: usize) -> Vec<u8> {
        let (newer, older) = self.buf.split_at(self.start);
        let skip = self.buf.len().saturating_sub(n);
        let mut out = Vec::with_capacity(self.buf.len() - skip);
        if skip < older.len() {
            out.extend_from_slice(&older[skip..]);
            out.extend_from_slice(newer);
        } else {
            out.extend_from_slice(&newer[skip - older.len()..]);
        }
        out
    }
}

/// Where the cursor was when the view asked, as the output kept before then
/// leaves it, and where the echo takes it from there.
struct EchoCursor {
    terminal: avt::Terminal,
    cols: usize,
    /// The start of a character whose other bytes have not come.
    part: Vec<u8>,
    /// All the output that shaped the screen was read.
    whole: bool,
}

/// Whether `bytes` start with an absolute position, `CSI r;cH`.
fn is_position(bytes: &[u8]) -> bool {
    bytes.strip_prefix(b"\x1b[").is_some_and(|csi| {
        csi.iter()
            .find(|&&b| !b.is_ascii_digit() && b != b';')
            .is_some_and(|&b| b == b'H')
    })
}

impl EchoCursor {
    /// O(`before`), at most [`RECENT_OUTPUT`].
    fn at(before: &[u8], size: TerminalSize) -> Self {
        let (cols, rows) = (usize::from(size.cols()), usize::from(size.rows()));
        #[expect(clippy::expect_used, reason = "a `TerminalSize` is never empty")]
        let mut terminal = avt::Terminal::new(cols, rows).expect("a size with cells");
        terminal.feed(String::from_utf8_lossy(before).as_ref());
        Self {
            terminal,
            cols,
            part: Vec::new(),
            whole: true,
        }
    }

    /// From the last absolute position in `kept`, when what came before it is
    /// unknown: cut from the ring, or drawn by a resize or a picture. Unseen
    /// there, a scroll region, no autowrap, tab stops, a saved cursor, the
    /// alternate screen or an origin mode may be set. An origin mode offsets
    /// every position alike, but the others change where a newline, a wrap, a
    /// tab or a restore takes the cursor. So `None` without a position, or
    /// when more follows it than text on its row, `CR`, colors, erases,
    /// titles and modes that move nothing. O(`kept`).
    fn anchored(kept: &[u8], size: TerminalSize) -> Option<Self> {
        let from = (0..kept.len()).rev().find(|&at| is_position(&kept[at..]))?;
        let mut rest = &kept[from..];
        let mut cursor = Self::at(&[], size);
        cursor.whole = false;
        while let Some((&byte, next)) = rest.split_first() {
            if byte >= b' ' && byte != 0x7f {
                if !cursor.echoed(byte) {
                    return None;
                }
                rest = next;
                continue;
            }
            // A character cut off by a control is not one the cursor passed.
            if !cursor.part.is_empty() {
                return None;
            }
            let len = if let Some(csi) = rest.strip_prefix(b"\x1b[") {
                let end = csi.iter().position(|b| (0x40..=0x7e).contains(b))?;
                let still = match csi[end] {
                    // The first is the position itself: none comes later.
                    b'H' => true,
                    b'm' | b'K' | b'J' | b'X' => csi[..end]
                        .iter()
                        .all(|b| b.is_ascii_digit() || matches!(b, b';' | b':')),
                    b'h' | b'l' => {
                        matches!(&csi[..end], b"?7" | b"?25" | b"?1004" | b"?2004" | b"?9001")
                    }
                    _ => false,
                };
                still.then_some(end + 3)?
            } else if let Some(osc) = rest.strip_prefix(b"\x1b]") {
                let end = osc.iter().position(|&b| b == 0x07 || b == 0x1b)?;
                match osc[end..] {
                    [0x07, ..] => end + 3,
                    [0x1b, b'\\', ..] => end + 4,
                    _ => return None,
                }
            } else {
                matches!(byte, b'\r' | 0x07).then_some(1)?
            };
            let (control, after) = rest.split_at(len);
            cursor.terminal.feed(std::str::from_utf8(control).ok()?);
            rest = after;
        }
        Some(cursor)
    }

    /// Takes one byte of text. False when its character scrolled the screen,
    /// the cursor going back and no row down, or, without the whole output,
    /// left its row: it may wrap elsewhere or nowhere.
    fn echoed(&mut self, byte: u8) -> bool {
        self.part.push(byte);
        let Ok(text) = std::str::from_utf8(&self.part) else {
            return true;
        };
        if !self.whole && text.chars().any(char::is_control) {
            return false;
        }
        let before = self.terminal.cursor();
        self.terminal.feed(text);
        self.part.clear();
        let after = self.terminal.cursor();
        if self.whole {
            after.row > before.row || after.col >= before.col
        } else {
            after.row == before.row && after.col >= before.col
        }
    }

    /// Apply the position even when it only cancels a pending wrap. The
    /// terminal resolves the row relative to the margins in origin mode.
    fn position(&mut self, control: &[u8]) -> bool {
        if !self.part.is_empty() || !self.terminal.parser_in_ground_state() {
            return false;
        }
        let Ok(control) = std::str::from_utf8(control) else {
            return false;
        };
        let mut numbers = control[2..control.len() - 1].split(';').map(|n| {
            if n.is_empty() {
                Some(1)
            } else if n.bytes().all(|b| b.is_ascii_digit()) {
                n.parse::<u16>().ok().map(|v| usize::from(v.max(1)))
            } else {
                None
            }
        });
        let row = numbers.next().flatten();
        let col = numbers.next().unwrap_or(Some(1));
        let (cols, rows) = self.terminal.size();
        if numbers.next().is_some() || row.is_none_or(|r| r > rows) || col.is_none_or(|c| c > cols)
        {
            return false;
        }
        let before = self.terminal.cursor();
        self.terminal.feed(control);
        let after = self.terminal.cursor();
        before.row == after.row && before.col.min(self.cols - 1) == after.col
    }
}

/// Who listens to a session's output. Each kind has one slot, so a
/// recording, an agent pane's screen model and the keeping of commands'
/// output hear the same session without knowing of each other.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TapKind {
    Recording,
    /// The screen model of an agent pane (ADR 0037).
    Agent,
    /// Keeps each command's full output (ADR 0048).
    Outputs,
}

/// The taps, and whether the pump has ended: a tap put on after that would
/// never be ended, so none goes on.
#[derive(Default)]
struct TapSlot(Mutex<Taps>);

#[derive(Default)]
struct Taps {
    recording: Option<Arc<dyn OutputTap>>,
    agent: Option<Arc<dyn OutputTap>>,
    agent_reader: Option<tokio::task::JoinHandle<()>>,
    outputs: Option<Arc<dyn OutputTap>>,
    ended: bool,
}

impl Taps {
    fn slot(&mut self, kind: TapKind) -> &mut Option<Arc<dyn OutputTap>> {
        match kind {
            TapKind::Recording => &mut self.recording,
            TapKind::Agent => &mut self.agent,
            TapKind::Outputs => &mut self.outputs,
        }
    }

    /// Every tap, cloned so they are called outside the lock. O(1).
    fn all(&self) -> [Option<Arc<dyn OutputTap>>; 3] {
        [
            self.recording.clone(),
            self.agent.clone(),
            self.outputs.clone(),
        ]
    }
}

impl std::fmt::Debug for TapSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let taps = lock(&self.0);
        f.debug_struct("TapSlot")
            .field("recording", &taps.recording.is_some())
            .field("agent", &taps.agent.is_some())
            .field("outputs", &taps.outputs.is_some())
            .field("ended", &taps.ended)
            .finish()
    }
}

impl SessionManager {
    pub fn new(config: SessionConfig) -> Self {
        Self {
            config,
            used: Mutex::default(),
            sessions: Arc::default(),
            ended: Arc::new(Mutex::new(EndedSessions::new(64))),
            closing: Arc::default(),
            page: AtomicU64::new(0),
            transfers: std::sync::OnceLock::new(),
            device_authorizer: Arc::default(),
            outputs: std::sync::OnceLock::new(),
            observer: std::sync::OnceLock::new(),
        }
    }

    /// Gives each session attached from now on the [`TapKind::Outputs`] tap
    /// `maker` makes. Set once; sessions attached before have none.
    pub fn set_outputs_tap_maker(&self, maker: Arc<dyn TapMaker>) {
        let _ = self.outputs.set(maker);
    }

    /// Claims the pane of each session attached from now on, and feeds the
    /// observer from those it owns. Set once; sessions attached before are
    /// not claimed.
    pub fn set_observer_feed(&self, feed: Arc<crate::observer::feed::Feed>) {
        let _ = self.observer.set(feed);
    }

    /// Lets sessions that can carry one take file transfers (ADR 0025),
    /// asking `host`. Sessions attached before are not changed.
    pub fn set_transfer_host(&self, host: Arc<dyn TransferHost>) {
        let _ = self.transfers.set(host);
    }

    /// The user's answer to offer `offer` of session `id`'s host: a
    /// folder to receive into, files to send, or no. An answer to any other
    /// offer (a second click, or one that came after the offer went) is
    /// ignored.
    pub fn answer_transfer(
        &self,
        id: SessionId,
        offer: u64,
        answer: TransferAnswer,
    ) -> Result<(), SessionError> {
        let control = self.control(id)?;
        // Only the offer waiting now: none is kept for one still to come.
        if !lock(&control.recent).transferring
            || control.transfer_offer.load(Ordering::Relaxed) != offer
        {
            return Ok(());
        }
        *lock(&control.transfer_answer) = Some((offer, answer));
        control.transfer_answered.notify_one();
        Ok(())
    }

    /// The offer session `id`'s host made that waits for the user: its
    /// number and what it asks.
    pub fn waiting_offer(&self, id: SessionId) -> Result<Option<(u64, Wants)>, SessionError> {
        let control = self.control(id)?;
        let wants = match control.transfer_waiting.load(Ordering::Acquire) {
            1 => Wants::Receive,
            2 => Wants::Send,
            _ => return Ok(None),
        };
        Ok(Some((
            control.transfer_offer.load(Ordering::Relaxed),
            wants,
        )))
    }

    /// Stops session `id`'s transfer, or declines its offer. Nothing when
    /// none runs.
    pub fn cancel_transfer(&self, id: SessionId) -> Result<(), SessionError> {
        let control = self.control(id)?;
        if lock(&control.recent).transferring {
            Self::cancel(&control);
        }
        Ok(())
    }

    fn cancel(control: &SessionControl) {
        control.transfer_cancel_offer.store(
            control.transfer_offer.load(Ordering::Relaxed),
            Ordering::Relaxed,
        );
        control.transfer_cancel.notify_one();
    }

    pub fn reserve(&self) -> Result<SessionSlot, SessionError> {
        self.reserve_as(new_id())
    }

    /// The same for a session from before this run of the app.
    ///
    /// # Errors
    /// As [`reserve`](Self::reserve), and [`SessionError::Here`] when this run
    /// had it already: taken up again, it would have two connections that
    /// push each other out.
    pub fn reserve_as(&self, id: SessionId) -> Result<SessionSlot, SessionError> {
        if !lock(&self.used).insert(id) {
            return Err(SessionError::Here(id));
        }
        Ok(SessionSlot {
            size: TerminalSize::default(),
            id,
        })
    }

    /// Starts moving `stream`'s output to `sink`, the session's first view
    /// ([`FIRST_VIEW`]), until the stream ends.
    ///
    /// A sink whose page is gone opened this for nobody: no page knows the
    /// id, so the session ends at once instead of running unseen.
    ///
    /// Must be called inside a tokio runtime: it spawns the session's pump.
    pub fn attach(
        &self,
        slot: SessionSlot,
        stream: TerminalStream,
        sink: impl OutputSink,
        meta: SessionMeta,
    ) -> SessionId {
        let follower = sink.follower();
        self.run(slot, stream, Some(Box::new(sink)), meta, follower)
    }

    /// Goes on with a session from before this run of the app, with no view
    /// yet: [`attach_view`](Self::attach_view) shows it.
    ///
    /// Must be called inside a tokio runtime, as [`attach`](Self::attach).
    pub fn attach_kept(
        &self,
        slot: SessionSlot,
        stream: TerminalStream,
        meta: SessionMeta,
        follower: Option<Arc<dyn crate::ports::StreamFollower>>,
    ) -> SessionId {
        self.run(slot, stream, None, meta, follower)
    }

    /// Lists a session from before this run that is over, with `words` in
    /// place of the last screen nobody has. `told` runs once it is closed.
    pub fn keep_ended(
        &self,
        slot: SessionSlot,
        meta: SessionMeta,
        words: &str,
        end: SessionEnd,
        told: Option<Told>,
    ) {
        let (id, size) = slot.into_parts();
        let mut screen = screen::ScreenHistory::new(size);
        screen.output(words.as_bytes());
        let mut ended = lock(&self.ended);
        ended.keep(id, screen, 0, meta, end, false);
        if let Some(told) = told {
            ended.tell_once_closed(id, told);
        }
    }

    #[expect(
        clippy::too_many_lines,
        reason = "session startup and the stale page automatic close"
    )]
    fn run(
        &self,
        slot: SessionSlot,
        stream: TerminalStream,
        sink: Option<Box<dyn OutputSink>>,
        meta: SessionMeta,
        follower: Option<Arc<dyn crate::ports::StreamFollower>>,
    ) -> SessionId {
        let TerminalStream {
            input,
            events,
            terminator,
        } = stream;
        let (id, size) = slot.into_parts();
        let page = sink.as_ref().and_then(|sink| sink.page());
        // A kept one has its screen to paint, whatever its agent's tap does.
        let kept = sink.is_none();
        let terminator: Arc<dyn Terminator> = Arc::from(terminator);
        if let Some(sink) = sink.as_ref().filter(|_| terminator.outlives()) {
            sink.send_answered();
        }
        let (agent, queries) = (meta.agent, query_input(&meta, terminator.as_ref(), &input));
        let feed = self.observer.get().cloned();
        // Claimed before the pump starts, so the feed hears the first byte,
        // and before the handle reaches the view.
        let observed = feed
            .as_ref()
            .and_then(|feed| feed.attach(id, &meta, terminator.probe_root()));
        let control = Arc::new(SessionControl {
            status: status_of(observed.as_deref(), kept),
            observed,
            screen: Mutex::new(screen::ScreenHistory::new(size)),
            desktop: Mutex::new(DesktopControl {
                grid: size,
                observer: None,
            }),
            acks: Mutex::new(Acks {
                view: FIRST_VIEW,
                bytes: 0,
            }),
            last_view: AtomicU32::new(FIRST_VIEW),
            ..SessionControl::default()
        });
        // In place before the pump starts: it hears the first byte.
        if let Some(maker) = self.outputs.get() {
            lock(&control.tap.0).outputs = maker.tap(id, &meta);
        }
        let transfer = match (meta.transfers, self.transfers.get()) {
            (true, Some(host)) => Some(transfer_wire(id, host, &input, &control)),
            _ => None,
        };
        let (views, view_requests) = mpsc::channel(1);
        {
            let mut sessions = lock(&self.sessions);
            if page.is_none_or(|page| page == self.page.load(Ordering::Relaxed)) {
                sessions.insert(
                    id,
                    SessionEntry {
                        views,
                        control_revision: 0,
                        local_generation: Arc::new(()),
                        input,
                        control: Arc::clone(&control),
                        meta: meta.clone(),
                        project: SessionProject::new(&meta, kept),
                        terminator: Arc::downgrade(&terminator),
                    },
                );
            } else {
                debug!(%id, "the page that opened this session is gone; ending it");
                // It is still an automatic replacement: a survivor warning must
                // outlive this close. Set it before the pump can see the close.
                control.preserve_recovery.store(true, Ordering::Release);
                control.automatic_close.store(true, Ordering::Release);
                terminator.preserve_recovery();
                let closing = Arc::new(Closing::new(
                    Arc::clone(&control),
                    Some(Arc::clone(&terminator)),
                    false,
                ));
                lock(&self.closing).insert(id, closing);
                control.closed.notify_one();
            }
        }

        let mut pump = Pump {
            queries,
            view_requests,
            id,
            meta,
            events,
            view: sink.map(|sink| View {
                number: FIRST_VIEW,
                sink,
            }),
            delivered: 0,
            desktop_pending: Vec::new(),
            desktop_gapped: false,
            desktop_marks: Vec::new(),
            control,
            terminator,
            batcher: OutputBatcher::new(self.config.flush_bytes),
            watermarks: self.config.watermarks,
            flow: FlowControl::new(self.config.watermarks),
            flush_interval: self.config.flush_interval,
            close_grace: self.config.close_grace,
            last_flush: None,
            closing: false,
            transfer,
            agent_tap: AgentTap::at_start(agent && !kept),
        };
        let close = Close {
            registry: Arc::clone(&self.sessions),
            ending: Arc::clone(&self.closing),
            ended: Arc::clone(&self.ended),
            authorizer: Arc::clone(&self.device_authorizer),
            follower,
            feed,
        };
        tokio::spawn(async move {
            let end = pump.run().await;
            close.after(pump, end).await;
        });
        debug!(%id, "session opened");
        id
    }

    /// Grants a paired connection control after its authorized Take control
    /// request. Callers keep the returned grant on that connection, never in
    /// client-supplied request data. Watching requires no grant.
    pub fn take_control(&self, id: SessionId) -> Result<SessionLease, SessionError> {
        let lease = SessionLease(Arc::new(None));
        self.set_controller(id, Some(lease.clone()))?;
        Ok(lease)
    }

    /// Takes control back for the local desktop. Its existing input and resize
    /// entry points have control by default until the first peer takes it.
    pub fn take_local_control(&self, id: SessionId) -> Result<(), SessionError> {
        self.set_controller(id, None)
    }

    /// Reclaims only the grant the desktop actually showed for this session.
    pub fn take_local_control_at(&self, id: SessionId, revision: u32) -> Result<(), SessionError> {
        self.set_controller_at(id, None, Some(revision))
    }

    /// The desktop's current right to write and its revision. Replacing a
    /// desktop subscription closes its old stream; closing the session ends it.
    pub fn watch_local_control(
        &self,
        id: SessionId,
    ) -> Result<watch::Receiver<(bool, u32, TerminalSize)>, SessionError> {
        let sessions = lock(&self.sessions);
        let entry = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
        let controller = lock(&entry.control.controller);
        let mut desktop = lock(&entry.control.desktop);
        let (sender, receiver) = watch::channel((
            controller.holder.is_none(),
            entry.control_revision,
            desktop.grid,
        ));
        desktop.observer = Some(sender);
        Ok(receiver)
    }

    fn set_controller(
        &self,
        id: SessionId,
        next: Option<SessionLease>,
    ) -> Result<(), SessionError> {
        self.set_controller_at(id, next, None)
    }

    fn set_controller_at(
        &self,
        id: SessionId,
        next: Option<SessionLease>,
        observed: Option<u32>,
    ) -> Result<(), SessionError> {
        let mut sessions = lock(&self.sessions);
        let entry = sessions.get_mut(&id).ok_or(SessionError::NotFound(id))?;
        let mut controller = lock(&entry.control.controller);
        if observed.is_some_and(|revision| revision != entry.control_revision) {
            return Err(SessionError::ControlChanged);
        }
        if controller.holder.is_none() && next.is_none() {
            return Ok(());
        }
        // Keep admitted bytes and resizes ordered across the handoff, including
        // a writer already working on part of a paste.
        if entry.control.pending_writes.load(Ordering::Acquire) != 0 {
            return Err(SessionError::ControlBusy);
        }
        entry.control_revision = entry
            .control_revision
            .checked_add(1)
            .ok_or(SessionError::ControlChanged)?;
        if next.is_none() {
            entry.local_generation = Arc::new(());
        }
        controller.holder = next;
        let desktop = lock(&entry.control.desktop);
        if let Some(sender) = &desktop.observer {
            sender.send_replace((
                controller.holder.is_none(),
                entry.control_revision,
                desktop.grid,
            ));
        }
        Ok(())
    }

    /// Admits input from a peer. An attached watcher supplies no grant.
    pub async fn write_from_peer(
        &self,
        id: SessionId,
        lease: Option<&SessionLease>,
        data: Vec<u8>,
    ) -> Result<(), SessionError> {
        self.send(id, InputSource::Peer(lease), TerminalInput::Data(data))
            .await
    }

    /// Sends keystrokes or pasted bytes. Waits when the stream's input queue
    /// is full, so a stalled remote slows the caller instead of dropping input.
    pub async fn write(&self, id: SessionId, data: Vec<u8>) -> Result<(), SessionError> {
        self.send(id, InputSource::Desktop, TerminalInput::Data(data))
            .await
    }

    /// An automatic action belongs to the current prompt. If the PTY is busy,
    /// report it immediately instead of retaining bytes (especially Ctrl+C).
    pub(crate) fn try_reserve_input(
        &self,
        id: SessionId,
    ) -> Result<Option<DesktopInputPermit>, SessionError> {
        let (sender, generation, observed) = {
            let sessions = lock(&self.sessions);
            let entry = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
            entry.check_controller(InputSource::Desktop)?;
            (
                entry.input.clone(),
                Arc::clone(&entry.local_generation),
                entry.control.observed.clone(),
            )
        };
        match sender.try_reserve_owned() {
            Ok(permit) => Ok(Some(DesktopInputPermit {
                permit,
                generation,
                observed,
            })),
            Err(mpsc::error::TrySendError::Full(_)) => Ok(None),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(SessionError::NotFound(id)),
        }
    }

    pub(crate) fn admit_text(
        &self,
        id: SessionId,
        permit: DesktopInputPermit,
        text: String,
        check: (crate::ports::BeginWrite, crate::ports::ReportWrite),
        complete: Option<crate::ports::ReportComplete>,
        at_once: bool,
    ) -> Result<bool, SessionError> {
        let interrupt = text.contains(char::from(3));
        let line = text.bytes().any(|b| SUBMITS.contains(&b));
        // Scanned before the lock; reported once the text is admitted.
        let (lines, suspend) = permit
            .observed
            .as_ref()
            .map_or((0, false), |feed| feed.scan_input(text.as_bytes()));
        let sessions = lock(&self.sessions);
        let entry = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
        entry.check_controller(InputSource::Desktop)?;
        if !Arc::ptr_eq(&permit.generation, &entry.local_generation) {
            return Err(SessionError::Watching);
        }
        if Self::gate(&entry.control, false)? {
            if entry.input.is_closed() {
                return Err(SessionError::NotFound(id));
            }
            let pending = &entry.control.pending_writes;
            let delivery = if at_once {
                InputDelivery::at_once(pending, check)
            } else if let Some(delivery) =
                InputDelivery::reserve_with_completion(pending, Some(check), complete)
            {
                delivery
            } else {
                return Ok(false);
            };
            if !interrupt {
                entry.control.inputs.fetch_add(1, Ordering::Relaxed);
            }
            if line {
                entry.control.line_sent.store(true, Ordering::Relaxed);
            }
            permit
                .permit
                .send(TerminalInput::Text(text).with_delivery(Some(delivery)));
            // Not under the registry's lock.
            drop(sessions);
            if let Some(observed) = permit.observed {
                observed.accepted_input(lines, suspend);
            }
        }
        Ok(true)
    }

    /// Nothing may reach a session while a transfer runs: keys would go
    /// into the protocol. A write with Ctrl+C in it cancels the transfer
    /// instead, and is not sent.
    fn gate(control: &SessionControl, interrupt: bool) -> Result<bool, SessionError> {
        if !lock(&control.recent).transferring {
            return Ok(true);
        }
        if interrupt {
            Self::cancel(control);
            return Ok(false);
        }
        Err(SessionError::Transferring)
    }

    /// Sends typed or pasted text, which the stream converts to its
    /// shell's character set. Waits as [`Self::write`] does.
    pub async fn write_text(&self, id: SessionId, text: String) -> Result<(), SessionError> {
        self.send(id, InputSource::Desktop, TerminalInput::Text(text))
            .await
    }

    /// Sends a secret as typed text; the stream wipes it once sent.
    pub async fn write_secret(&self, id: SessionId, secret: Secret) -> Result<(), SessionError> {
        self.send(id, InputSource::Desktop, TerminalInput::Secret(secret))
            .await
    }

    /// Bytes of output the session has shown so far, counted as they come,
    /// before they are batched for the view: a view that has parsed fewer
    /// has not seen all of it.
    pub fn received(&self, id: SessionId) -> Result<u64, SessionError> {
        Ok(self.control(id)?.received.load(Ordering::Relaxed))
    }

    /// The last [`PROMPT_TAIL`] bytes of output, and how many came in all.
    /// After a holder's picture they begin with the row its cursor is on, as
    /// the line the output ends on is the screen's. O(`PROMPT_TAIL`).
    pub fn tail(&self, id: SessionId) -> Result<(Vec<u8>, u64), SessionError> {
        let control = self.control(id)?;
        let recent = lock(&control.recent);
        let received = control.received.load(Ordering::Relaxed);
        Ok((recent.prompt_tail(received, PROMPT_TAIL), received))
    }

    /// Whether the output after its first `seen` bytes holds a line feed
    /// or a prompt mark (OSC 133;A), or more of it came than is kept, or a
    /// holder's picture replaced the screen: the line the view had when it
    /// parsed `seen` bytes may be gone.
    /// O(`RECENT_OUTPUT`).
    pub fn moved_on(&self, id: SessionId, seen: u64) -> Result<bool, SessionError> {
        let control = self.control(id)?;
        let recent = lock(&control.recent);
        Ok(recent.moved_on(control.received.load(Ordering::Relaxed), seen))
    }

    /// Whether a holder's picture, or what a new link of it brought first, is
    /// not painted to its end yet: the line the output ends on may not be shown.
    pub fn picture_pending(&self, id: SessionId) -> Result<bool, SessionError> {
        let sessions = lock(&self.sessions);
        let entry = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
        let screen = lock(&entry.control.screen);
        Ok(entry.picture_pending(&screen))
    }

    /// No confirmation while the terminal picture is incomplete.
    pub(crate) fn shown_question(
        &self,
        id: SessionId,
        cli: Option<AgentCli>,
    ) -> Result<Option<Shown>, SessionError> {
        let control = self.control(id)?;
        let mut screen = lock(&control.screen);
        Ok(screen.shown_question(cli))
    }

    /// Hold every participating pane's output at one point through the
    /// nonblocking first write. A source prompt can reach the pump before
    /// the renderer tells us its input epoch changed. With `confirmed`,
    /// `target` must still show that [`Self::shown_question`].
    pub(crate) fn start_guarded_input(
        &self,
        target: SessionId,
        guards: &[crate::agents::InputGuard],
        source_echo: &[u8],
        confirmed: Option<Shown>,
        start: impl FnOnce() -> std::task::Poll<bool>,
    ) -> Result<(), Refusal> {
        let mut panes = Vec::with_capacity(guards.len() + 1);
        panes.push((target, None));
        panes.extend(guards.iter().map(|guard| (guard.session, guard.seen)));
        // Lock each ring once, in session order. The oldest seen offset
        // covers all line guards for the same pane.
        panes.sort_unstable_by_key(|&(id, seen)| (id, seen.unwrap_or(u64::MAX)));
        panes.dedup_by_key(|(id, _)| *id);

        let sessions = lock(&self.sessions);
        let mut outputs = Vec::with_capacity(panes.len());
        for (id, seen) in panes {
            let entry = sessions.get(&id).ok_or(Refusal::Retargeted)?;
            // Before the ring's lock, which the pump takes first.
            let mut screen = lock(&entry.control.screen);
            let (size, painted) = (screen.size(), entry.picture_pending(&screen));
            // Its last line is the one before the picture until the picture
            // ends, and the line it shows is recorded with that end.
            if painted {
                return Err(Refusal::PromptMoved);
            }
            let confirmed = confirmed.filter(|_| id == target);
            if confirmed.is_some_and(|it| screen.shown_question(it.cli) != Some(it)) {
                return Err(Refusal::Changed);
            }
            let recent = lock(&entry.control.recent);
            if recent.transferring {
                return Err(Refusal::Transferring);
            }
            let received = entry.control.received.load(Ordering::Relaxed);
            // Output the screen does not have yet can hold another question.
            if confirmed.is_some() && entry.control.drawn.load(Ordering::Relaxed) != received {
                return Err(Refusal::Changed);
            }
            drop(screen);
            let echo = if id == target { &[][..] } else { source_echo };
            if seen.is_some_and(|seen| !recent.still_completing(received, seen, echo, size)) {
                return Err(Refusal::PromptMoved);
            }
            outputs.push((recent, received));
        }
        // The line the screen shows now, a picture's too.
        if outputs
            .iter()
            .any(|(recent, received)| at_secret_prompt(&recent.prompt_tail(*received, PROMPT_TAIL)))
        {
            return Err(Refusal::SecretPrompt);
        }
        match start() {
            std::task::Poll::Ready(true) => Ok(()),
            std::task::Poll::Ready(false) => Err(Refusal::Failed),
            std::task::Poll::Pending => Err(Refusal::Busy),
        }
    }

    /// The last [`RECENT_OUTPUT`] bytes of output, kept in memory only.
    /// O(`RECENT_OUTPUT`).
    pub fn recent(&self, id: SessionId) -> Result<Vec<u8>, SessionError> {
        Ok(lock(&self.control(id)?.recent).last(RECENT_OUTPUT))
    }

    /// The text on the session's screen, for an agent's `read` (#1187). See
    /// `ScreenHistory::screen_text`.
    ///
    /// # Errors
    /// [`SessionError::NotFound`] for a session that has ended, and
    /// [`SessionError::ScreenCheckpointUnavailable`] for a screen the model
    /// cannot draw.
    pub fn screen_text(&self, id: SessionId, asking: bool) -> Result<String, SessionError> {
        let control = self.control(id)?;
        lock(&control.screen).screen_text(asking)
    }

    /// Whether what keeps the session is out of reach, so that input waits.
    pub fn away(&self, id: SessionId) -> Result<bool, SessionError> {
        Ok(self.control(id)?.away.load(Ordering::Relaxed))
    }

    /// Marks the output so far as filled at: `false` when it was already,
    /// with nothing shown since, so one prompt is filled once.
    pub fn mark_filled(&self, id: SessionId, at: u64) -> Result<bool, SessionError> {
        let control = self.control(id)?;
        Ok(control.filled_at.swap(at, Ordering::Relaxed) != at)
    }

    pub async fn resize(&self, id: SessionId, size: TerminalSize) -> Result<(), SessionError> {
        self.resize_from(id, InputSource::Desktop, size).await
    }

    /// Applies only the controlling peer's dimensions to the shared terminal.
    pub async fn resize_from_peer(
        &self,
        id: SessionId,
        lease: Option<&SessionLease>,
        size: TerminalSize,
    ) -> Result<(), SessionError> {
        self.resize_from(id, InputSource::Peer(lease), size).await
    }

    async fn resize_from(
        &self,
        id: SessionId,
        source: InputSource<'_>,
        size: TerminalSize,
    ) -> Result<(), SessionError> {
        self.send(id, source, TerminalInput::Resize(size)).await
    }

    /// The session's foreground activity (see [`Terminator::foreground`]).
    /// The local probe runs on a blocking thread.
    ///
    /// # Errors
    /// [`SessionError::NotFound`] for a session that has ended.
    pub async fn foreground(&self, id: SessionId) -> Result<Foreground, SessionError> {
        let terminator = lock(&self.sessions)
            .get(&id)
            .and_then(|entry| entry.terminator.upgrade())
            .ok_or(SessionError::NotFound(id))?;
        Ok(tokio::task::spawn_blocking(move || terminator.foreground())
            .await
            .unwrap_or_default())
    }

    /// Has the keeper of the session become one of `to` while it runs (see
    /// [`Terminator::renew`]).
    ///
    /// # Errors
    /// The reason. The session goes on as it is.
    pub async fn renew(
        &self,
        id: SessionId,
        to: Vec<tauminus_domain::hold::Upgrade>,
    ) -> Result<(), String> {
        let terminator = lock(&self.sessions)
            .get(&id)
            .and_then(|entry| entry.terminator.upgrade())
            .ok_or("the session ended")?;
        terminator.renew(to).await
    }

    /// Records that view `view` has processed `bytes` of output. One from a
    /// view that was replaced counts for nothing: its bytes are not the ones
    /// the current view has in flight.
    pub fn acknowledge(&self, id: SessionId, view: u32, bytes: usize) -> Result<(), SessionError> {
        if lock(&self.ended).acknowledges(id) {
            return Ok(());
        }
        let control = self.control(id)?;
        {
            let mut acks = lock(&control.acks);
            if acks.view != view {
                return Ok(());
            }
            acks.bytes = acks.bytes.saturating_add(bytes);
        }
        control.acked.notify_one();
        Ok(())
    }

    /// Puts `tap` in the session's `kind` slot, or takes it off with
    /// `None`, returning the one it replaces; that one hears nothing more
    /// but is not ended, which is the caller's to do, except an outputs
    /// tap, which is ended here. The other slots are left alone. An agent's
    /// tap hears the status changes pending now from the pump, between two
    /// batches, so none comes before the bytes of a batch it hears.
    pub fn set_tap(
        &self,
        id: SessionId,
        kind: TapKind,
        tap: Option<Arc<dyn OutputTap>>,
    ) -> Result<Option<Arc<dyn OutputTap>>, SessionError> {
        self.install_tap(id, kind, tap, None)
    }

    pub(crate) fn install_tap(
        &self,
        id: SessionId,
        kind: TapKind,
        tap: Option<Arc<dyn OutputTap>>,
        reader: Option<tokio::task::JoinHandle<()>>,
    ) -> Result<Option<Arc<dyn OutputTap>>, SessionError> {
        let control = self.control(id)?;
        let mut taps = lock(&control.tap.0);
        if taps.ended {
            return Err(SessionError::NotFound(id));
        }
        let replaced = std::mem::replace(taps.slot(kind), tap);
        if matches!(kind, TapKind::Agent) {
            taps.agent_reader = reader;
            // After the tap is in place, under the lock, so what the pump
            // reads next is tapped from its first byte.
            control.agent_tap_set.notify_one();
        }
        drop(taps);
        // An outputs tap hears nothing more: it ends, so what it holds for
        // the session is let go.
        if let (TapKind::Outputs, Some(replaced)) = (kind, &replaced) {
            replaced.end();
        }
        Ok(replaced)
    }

    /// Ends the session. The stream is terminated even while output is
    /// paused; output already in flight and the exit notification still
    /// reach the sink. A session that ended already is forgotten.
    pub fn close(&self, id: SessionId) -> Result<(), SessionError> {
        let wake = {
            let mut sessions = lock(&self.sessions);
            if let Some(entry) = sessions.remove(&id) {
                if entry.control.preserve_recovery.load(Ordering::Acquire)
                    && let Some(terminator) = entry.terminator.upgrade()
                {
                    terminator.preserve_recovery();
                }
                Some(Arc::clone(&entry.control))
            } else if let Some(closing) = lock(&self.closing).get(&id).cloned() {
                closing.explicit.store(true, Ordering::Release);
                if let Some(terminator) = &closing.terminator {
                    terminator.close(closing.control.preserve_recovery.load(Ordering::Acquire));
                }
                Some(Arc::clone(&closing.control))
            } else {
                None
            }
        };
        if let Some(control) = wake {
            control.closed.notify_one();
            return Ok(());
        }
        let mut ended = lock(&self.ended);
        if ended.close_recovery(id) {
            return Err(view::pending_recovery());
        }
        if ended.forget(id) {
            Ok(())
        } else {
            Err(SessionError::NotFound(id))
        }
    }

    /// Ends those of `ids` that would go on without the app, and waits as
    /// [`close_and_wait`](Self::close_and_wait) does, for all of them at once.
    /// The app ends after this, so none is let go after the close grace: a
    /// keeper that is slow to answer has all of [`RELEASE_WAIT`].
    pub async fn close_outliving(&self, ids: &[SessionId]) {
        let ending: Vec<_> = {
            let sessions = lock(&self.sessions);
            let outlives =
                |entry: &&SessionEntry| entry.terminator.upgrade().is_some_and(|t| t.outlives());
            let named = ids.iter().filter_map(|id| sessions.get(id));
            let controls = named.filter(outlives);
            controls.map(|entry| Arc::clone(&entry.control)).collect()
        };
        for control in &ending {
            control.last_wait.store(true, Ordering::Release);
            control.closed.notify_one();
        }
        let ended = async {
            for control in &ending {
                control.released().await;
            }
        };
        let _ = tokio::time::timeout(RELEASE_WAIT, ended).await;
    }

    /// Ends the sessions opened from saved host `host`, and waits as
    /// [`close_and_wait`](Self::close_and_wait) does. Before the host's
    /// holders are told to end what they keep there, so that each session
    /// knows its end was asked for. They stay listed until their tabs close.
    /// A lost one whose program is still looked for has the close grace only:
    /// the removal of the host waits for no more.
    pub async fn close_opened_from(&self, host: &tauminus_domain::HostId) {
        let ending: Vec<_> = {
            let sessions = lock(&self.sessions);
            let from = |entry: &&SessionEntry| entry.meta.opened_from.as_ref() == Some(host);
            let entries = sessions.values().filter(from);
            entries
                .map(|entry| {
                    let terminator = entry.terminator.upgrade();
                    let checking = terminator.is_some_and(|one| one.checking_survivor());
                    let wait = if checking {
                        self.config.close_grace
                    } else {
                        RELEASE_WAIT
                    };
                    (Arc::clone(&entry.control), wait)
                })
                .collect()
        };
        let now = Instant::now();
        for (control, _) in &ending {
            control.closed.notify_one();
        }
        for (control, wait) in &ending {
            let _ = tokio::time::timeout_at(now + *wait, control.released()).await;
        }
    }

    /// Ends the session and waits up to [`RELEASE_WAIT`] for its pump to finish.
    ///
    /// # Errors
    /// [`SessionError::NotFound`] when no such session is open.
    pub async fn close_and_wait(&self, id: SessionId) -> Result<(), SessionError> {
        self.close_with_recovery(id, false).await
    }

    /// Closes an automatically replaced terminal without dismissing an unread
    /// recovery record, including one transferred while its pump finishes.
    ///
    /// # Errors
    /// [`SessionError::NotFound`] when no such session is open.
    pub async fn close_preserving_recovery(&self, id: SessionId) -> Result<(), SessionError> {
        self.close_with_recovery(id, true).await
    }

    #[expect(
        clippy::too_many_lines,
        reason = "one close path shared by live, closing and ended sessions"
    )]
    async fn close_with_recovery(
        &self,
        id: SessionId,
        preserve_recovery: bool,
    ) -> Result<(), SessionError> {
        // Pick running vs closing vs ended under the registry lock that the pump
        // holds while transferring recovery ownership to EndedSessions.
        let (closing, wake) = {
            let mut sessions = lock(&self.sessions);
            let mut closing_map = lock(&self.closing);
            if preserve_recovery
                && sessions.get(&id).is_some_and(|entry| {
                    entry
                        .terminator
                        .upgrade()
                        .is_some_and(|terminal| terminal.recovery().is_some())
                })
            {
                return Ok(());
            }
            if let Some(entry) = sessions.remove(&id) {
                entry
                    .control
                    .preserve_recovery
                    .fetch_or(preserve_recovery, Ordering::AcqRel);
                entry
                    .control
                    .automatic_close
                    .fetch_or(preserve_recovery, Ordering::AcqRel);
                let terminator = entry.terminator.upgrade();
                if entry.control.preserve_recovery.load(Ordering::Acquire)
                    && let Some(terminator) = &terminator
                {
                    terminator.preserve_recovery();
                }
                let closing = Arc::new(Closing::new(
                    Arc::clone(&entry.control),
                    terminator,
                    !preserve_recovery,
                ));
                closing_map.insert(id, Arc::clone(&closing));
                (Some(closing), true)
            } else if let Some(closing) = closing_map.get(&id).cloned() {
                let mut wake = false;
                if !preserve_recovery
                    && !closing.explicit.swap(true, Ordering::AcqRel)
                    && let Some(terminator) = &closing.terminator
                {
                    terminator.close(closing.control.preserve_recovery.load(Ordering::Acquire));
                    wake = true;
                }
                (Some(closing), wake)
            } else {
                (None, false)
            }
        };
        let Some(closing) = closing else {
            let forgotten = if preserve_recovery {
                lock(&self.ended).close_preserving_recovery(id)
            } else {
                self.dismiss_recovery(id, None).await?;
                lock(&self.ended).forget(id)
            };
            return if forgotten {
                Ok(())
            } else {
                Err(SessionError::NotFound(id))
            };
        };
        let control = &closing.control;
        if wake {
            control.closed.notify_one();
        }
        if !preserve_recovery {
            closing.explicit_waiters.fetch_add(1, Ordering::AcqRel);
        }
        let released = tokio::time::timeout(RELEASE_WAIT, control.released()).await;
        if released.is_err() {
            if !preserve_recovery {
                closing.explicit_waiters.fetch_sub(1, Ordering::AcqRel);
            }
            // The caller's wait is bounded. An automatic close keeps its
            // outcome owner until the real end arrives; an explicit close says
            // that the outcome is still open and can be retried.
            if preserve_recovery {
                return Ok(());
            }
            let checking = (closing.terminator.as_ref()).is_some_and(|one| one.checking_survivor());
            let why = if checking {
                "Tauminus still checks whether its program runs. Try closing it again"
            } else {
                "The session is still closing. Try closing it again"
            };
            return Err(SessionError::RecoveryRecord(why.into()));
        }
        let _turn = closing.finish.lock().await;
        let result = if preserve_recovery && !closing.explicit.load(Ordering::Acquire) {
            let _ = lock(&self.ended).close_preserving_recovery(id);
            Ok(())
        } else if preserve_recovery && closing.explicit_waiters.load(Ordering::Acquire) > 0 {
            // The explicit caller owns the dismissal and its refusal.
            Ok(())
        } else {
            let dismissed = self.dismiss_recovery(id, None).await;
            if dismissed.is_ok() {
                lock(&self.ended).forget(id);
            }
            match dismissed {
                // The explicit caller has its answer already, and keeping the
                // unread warning is what an automatic close is for.
                Err(SessionError::RecoveryKept) if preserve_recovery => Ok(()),
                dismissed => dismissed,
            }
        };
        if !preserve_recovery {
            closing.explicit_waiters.fetch_sub(1, Ordering::AcqRel);
        }
        result
    }

    /// The session's OSC 7501 scanner and records.
    ///
    /// # Errors
    /// [`SessionError::NotFound`].
    pub fn status(&self, id: SessionId) -> Result<Arc<PaneStatus>, SessionError> {
        Ok(Arc::clone(&self.control(id)?.status))
    }

    pub fn meta(&self, id: SessionId) -> Result<SessionMeta, SessionError> {
        lock(&self.sessions)
            .get(&id)
            .map(|entry| entry.meta.clone())
            .ok_or(SessionError::NotFound(id))
    }

    /// Remember where the terminal was opened for as long as it runs.
    pub fn set_project(&self, id: SessionId, project: impl Into<Option<ProjectId>>) {
        if let Some(entry) = lock(&self.sessions).get_mut(&id) {
            let project = project.into();
            if let SessionProject::AwaitingTab(waiting) = &entry.project {
                let _ = waiting.send(project.clone());
            } else if project.is_none() {
                return;
            }
            entry.project = SessionProject::Known(project);
        }
    }

    /// A kept shell learns its project from its tab. Closing the shell
    /// while the tab is still missing ends the wait with an error.
    pub async fn notice_project(&self, id: SessionId) -> Result<Option<ProjectId>, SessionError> {
        let mut pending = {
            let sessions = lock(&self.sessions);
            let Some(entry) = sessions.get(&id) else {
                return Ok(None);
            };
            match &entry.project {
                SessionProject::Known(project) => return Ok(project.clone()),
                SessionProject::AwaitingTab(pending) => pending.subscribe(),
            }
        };
        pending
            .changed()
            .await
            .map_err(|_| SessionError::NotFound(id))?;
        Ok(pending.borrow().clone())
    }

    #[must_use]
    pub fn project(&self, id: SessionId) -> Option<ProjectId> {
        match &lock(&self.sessions).get(&id)?.project {
            SessionProject::Known(project) => project.clone(),
            SessionProject::AwaitingTab(_) => None,
        }
    }

    pub fn open_count(&self) -> usize {
        let sessions = lock(&self.sessions);
        let closing = lock(&self.closing);
        sessions.len() + closing.len()
    }

    fn control(&self, id: SessionId) -> Result<Arc<SessionControl>, SessionError> {
        lock(&self.sessions)
            .get(&id)
            .map(|entry| Arc::clone(&entry.control))
            .ok_or(SessionError::NotFound(id))
    }

    async fn send(
        &self,
        id: SessionId,
        source: InputSource<'_>,
        message: TerminalInput,
    ) -> Result<(), SessionError> {
        // Keys typed together come in one write: a Ctrl+C among them counts.
        let typed = match &message {
            TerminalInput::Data(bytes) => &bytes[..],
            TerminalInput::Text(text) => text.as_bytes(),
            TerminalInput::Secret(_) | TerminalInput::SecretBytes(_) | TerminalInput::Resize(_) => {
                &[]
            }
            TerminalInput::Pending(..) => unreachable!("tracking is attached below"),
        };
        let interrupt = typed.contains(&0x03);
        let line = typed.iter().any(|b| SUBMITS.contains(b));
        let prepare = || -> Result<_, SessionError> {
            let sessions = lock(&self.sessions);
            let entry = sessions.get(&id).ok_or(SessionError::NotFound(id))?;
            entry.check_controller(source)?;
            if !matches!(message, TerminalInput::Resize(_)) {
                if !Self::gate(&entry.control, interrupt)? {
                    return Ok(None);
                }
                if line {
                    entry.control.line_sent.store(true, Ordering::Relaxed);
                }
                if !interrupt && matches!(source, InputSource::Desktop) {
                    entry.control.inputs.fetch_add(1, Ordering::Relaxed);
                }
            }
            let size = match &message {
                TerminalInput::Resize(size) => Some(*size),
                _ => None,
            };
            let check = if size.is_some() || matches!(source, InputSource::Peer(_)) {
                let grant = match source {
                    InputSource::Peer(lease) => lease.cloned(),
                    InputSource::Desktop => None,
                };
                let shared = Arc::clone(&entry.control);
                let peer = matches!(source, InputSource::Peer(_));
                let authority = self.device_authorizer.get().cloned();
                let control = Arc::clone(&entry.control);
                Some(crate::ports::ControllerWrite {
                    authorize: Box::new(move |effect| {
                        let source = grant
                            .as_ref()
                            .map_or(InputSource::Desktop, |lease| InputSource::Peer(Some(lease)));
                        source
                            .with_access(id, authority.as_ref(), || {
                                let controller = lock(&shared.controller);
                                if controller.allows(source) {
                                    effect();
                                    true
                                } else {
                                    false
                                }
                            })
                            .unwrap_or(false)
                    }),
                    admitted: Box::new(move || {
                        if peer && size.is_none() && !interrupt {
                            control.inputs.fetch_add(1, Ordering::Relaxed);
                        }
                    }),
                    counted_at_enqueue: !peer,
                })
            } else {
                None
            };
            Ok(Some((
                entry.input.clone(),
                InputDelivery::queued(&entry.control.pending_writes, check),
                entry.control.observed.clone().filter(|_| !typed.is_empty()),
            )))
        };
        // An interrupt can cancel a transfer during admission, before a writer
        // sees it. Order that effect with revocation just like the first byte.
        let prepared = if interrupt && matches!(source, InputSource::Peer(Some(_))) {
            source
                .with_access(id, self.device_authorizer.get(), prepare)
                .ok_or(SessionError::Watching)?
        } else {
            prepare()
        }?;
        let Some((input, delivery, observed)) = prepared else {
            return Ok(());
        };
        // Scanned outside the registry's lock, and only for an observed pane.
        let (lines, suspend) = observed
            .as_ref()
            .map_or((0, false), |feed| feed.scan_input(typed));
        input
            .send(message.with_delivery(Some(delivery)))
            .await
            .map_err(|_| SessionError::NotFound(id))?;
        if let Some(observed) = observed {
            observed.accepted_input(lines, suspend);
        }
        Ok(())
    }
}

impl SessionControl {
    /// Apply a submission once, before the next output or a reader that
    /// starts before any output arrives.
    fn screen_after_input(&self) -> MutexGuard<'_, screen::ScreenHistory> {
        let mut screen = lock(&self.screen);
        if self.line_sent.swap(false, Ordering::Relaxed) {
            screen.line_sent();
        }
        screen
    }

    /// Waits until the session's pump ended.
    async fn released(&self) {
        loop {
            let woken = self.released_wake.notified();
            if self.released.load(Ordering::Acquire) {
                return;
            }
            woken.await;
        }
    }

    fn notify_resize(&self, size: TerminalSize) {
        let taps = lock(&self.tap.0).all();
        for tap in taps.into_iter().flatten() {
            tap.resize(size);
        }
        if let Some(reader) = self.screen_reader() {
            reader.resize(size);
        }
    }

    /// The observer's reader of the screen, of an observed pane.
    fn screen_reader(&self) -> Option<Arc<dyn OutputTap>> {
        self.observed.as_ref()?.screen().reader()
    }

    /// Waits until the observer asks for a reader; forever for a pane it does
    /// not observe.
    async fn reader_asked(&self) {
        match &self.observed {
            Some(observed) => observed.screen().asked().await,
            None => std::future::pending().await,
        }
    }
}

/// What a waiting offer asks, as `SessionControl::transfer_waiting` keeps
/// it.
fn wants_code(waiting: Option<(u64, Wants)>) -> u8 {
    match waiting {
        None => 0,
        Some((_, Wants::Receive)) => 1,
        Some((_, Wants::Send)) => 2,
    }
}

/// A poisoned lock only means another thread panicked while holding it. The
/// map holds no invariant that a panic can break halfway, so keep using it.
fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The file transfer of session `id`: the protocol's bytes reach the
/// terminal in order, without the pump waiting; `pending` counts what is
/// queued, which the transfer bounds, and items of an epoch before the
/// current one are dropped (see `transfer::Wire`).
fn transfer_wire(
    id: SessionId,
    host: &Arc<dyn TransferHost>,
    input: &mpsc::Sender<TerminalInput>,
    control: &SessionControl,
) -> transfer::Transfer {
    let (to_host, mut queued) = mpsc::unbounded_channel::<(u64, Vec<u8>)>();
    let pending = Arc::new(AtomicUsize::new(0));
    let epoch = Arc::new(AtomicU64::new(0));
    let input = input.clone();
    let (sent, current) = (Arc::clone(&pending), Arc::clone(&epoch));
    let drained = Arc::clone(&control.transfer_drained);
    tokio::spawn(async move {
        while let Some((of, bytes)) = queued.recv().await {
            let len = bytes.len();
            if of >= current.load(Ordering::Relaxed)
                && input.send(TerminalInput::Data(bytes)).await.is_err()
            {
                return;
            }
            if sent.fetch_sub(len, Ordering::Relaxed).saturating_sub(len) < transfer::LOW {
                drained.notify_one();
            }
        }
    });
    transfer::Transfer::new(
        id,
        Arc::clone(host),
        transfer::Wire {
            to_host,
            pending,
            epoch,
        },
        Arc::clone(&control.inputs),
    )
}

/// An id no session had before, in this run or another. The standard library
/// seeds each thread's hasher keys from the system's random source and never
/// gives one pair out twice, and `SipHash` under a secret key is a random
/// function: two of its outputs are 128 random bits.
fn new_id() -> SessionId {
    let keys = RandomState::new();
    let half = |n: u8| u128::from(keys.hash_one(n));
    SessionId::new((half(0) << 64) | half(1))
}

/// The observed pane's records, which its feed fills, else records of the
/// session's own.
/// `kept`: a session from before this run of the app, which its first
/// picture restores.
fn status_of(observed: Option<&crate::observer::feed::PaneFeed>, kept: bool) -> Arc<PaneStatus> {
    let status = observed.map_or_else(Arc::default, |feed| Arc::clone(feed.status()));
    status.await_restore(kept);
    status
}

/// Where the status query of a session is answered: a local or SSH terminal,
/// which says so that it reads OSC 7501. A holder answers for its own. Telnet,
/// serial and Mosh may have no terminal program at the other end, so no byte
/// goes there. Weak, so it never keeps the stream open.
fn query_input(
    meta: &SessionMeta,
    terminator: &dyn Terminator,
    input: &mpsc::Sender<TerminalInput>,
) -> Option<mpsc::WeakSender<TerminalInput>> {
    use tauminus_domain::SessionKind::{Local, Ssh};
    (matches!(meta.kind, Local | Ssh) && !terminator.outlives()).then(|| input.downgrade())
}

/// What to do once a session's stream ended.
struct Close {
    registry: Arc<Mutex<HashMap<SessionId, SessionEntry>>>,
    ending: Arc<Mutex<HashMap<SessionId, Arc<Closing>>>>,
    ended: Arc<Mutex<EndedSessions>>,
    authorizer: Arc<std::sync::OnceLock<Arc<dyn DeviceAuthorizer>>>,
    follower: Option<Arc<dyn crate::ports::StreamFollower>>,
    feed: Option<Arc<crate::observer::feed::Feed>>,
}

impl Close {
    /// Ends the taps, moves the session to those that ended, and answers the
    /// views that asked for it meanwhile.
    async fn after(self, mut pump: Pump, end: SessionEnd) {
        let id = pump.id;
        // Whoever follows the stream hears of its end even when no view does.
        if let Some(follower) = &self.follower {
            if !pump.closing && !end.lost {
                pump.drain_agent().await;
            }
            // Only a failure nobody asked for: not a close, not a lost link.
            if let Some(cause) = end.failure().filter(|_| !pump.closing) {
                follower.failed(cause);
            }
            follower.ended(end.lost);
        }
        // Taken out first: `end` may take a while to write its last lines.
        // An agent's tap set after the pump stopped had nobody to hand it the
        // changes the records hold; with no batch to come, it hears them here.
        let (taps, pending) = {
            let mut taps = lock(&pump.control.tap.0);
            taps.ended = true;
            let pending = taps
                .agent
                .clone()
                .filter(|_| pump.control.status.records().has_pending());
            let all = [
                taps.recording.take(),
                taps.agent.take(),
                taps.outputs.take(),
            ];
            (all, pending)
        };
        if let Some(agent) = pending {
            agent.reported();
        }
        for tap in taps.into_iter().flatten() {
            tap.end();
        }
        if let Some(observed) = &pump.control.observed {
            observed.screen().end();
        }
        if let Some(feed) = &self.feed {
            feed.ended(id, pump.meta.kind);
        }
        let recovery = pump.terminator.recovery();
        {
            let mut sessions = lock(&self.registry);
            // The live-to-ended handoff: reachable as closing until this point.
            let closing = lock(&self.ending).remove(&id);
            // Whether its tab is gone for good. Preserving the warning says
            // nothing about that: an explicit close can join an automatic one.
            let explicit = closing.map_or(pump.closing, |closing| {
                closing.explicit.load(Ordering::Acquire)
            });
            // Absent: it was closed, and nobody may ask for it again.
            if sessions.remove(&id).is_some() || recovery.is_some() {
                // An explicit close can remove the live entry before the loss
                // arrives. Its waiter still needs the checked recovery receipt.
                // A page that went as the stream ended saw nothing of it.
                pump.drop_gone_view();
                let screen = lock(&pump.control.screen).take();
                let meta = pump.meta.clone();
                let mut ended = lock(&self.ended);
                ended.keep(
                    id,
                    screen,
                    pump.delivered,
                    meta,
                    end,
                    pump.view.is_some() && recovery.is_none(),
                );
                if let Some(cleanup) = recovery.clone() {
                    ended.retain_recovery(id, cleanup, pump.view.as_ref().map(|view| view.number));
                    if explicit {
                        ended.close_recovery(id);
                    }
                }
                if end.lost && pump.terminator.outlives() {
                    let terminator = Arc::clone(&pump.terminator);
                    ended.tell_once_closed(id, Box::new(move || terminator.told()));
                } else {
                    pump.terminator.told();
                }
            } else {
                pump.terminator.told();
            }
        }
        if let Some(warning) = recovery.as_ref().and_then(|cleanup| cleanup.warning())
            && let Some(view) = &pump.view
        {
            view.sink.send_recovery_lost(warning);
        }
        // A view that asked as the stream ended is answered as one that asks
        // after.
        pump.view_requests.close();
        // Waits for a view that is putting its request in just now.
        while let Some(request) = pump.view_requests.recv().await {
            request.answer_ended(id, &self.ended);
        }
        // Reported after the removal. An issuer that records a grant and then
        // finds the session still listed is told here later.
        if let Some(authorizer) = self.authorizer.get() {
            authorizer.session_ended(id);
        }
        pump.control.released.store(true, Ordering::Release);
        pump.control.released_wake.notify_waiters();
        debug!(%id, "session ended");
    }
}

/// Moves one session's output from the stream to the view, and into the
/// screen model whether or not there is one.
struct Pump {
    /// Where the status query is answered (see [`query_input`]).
    queries: Option<mpsc::WeakSender<TerminalInput>>,
    view_requests: mpsc::Receiver<ViewRequest>,
    id: SessionId,
    meta: SessionMeta,
    events: mpsc::Receiver<TerminalEvent>,
    /// `None` while nobody watches: the stream is read all the same.
    view: Option<View>,
    /// Bytes taken from the batcher so far: the offset of the next batch.
    delivered: u64,
    desktop_pending: Vec<u8>,
    desktop_gapped: bool,
    desktop_marks: Vec<(usize, TerminalSize)>,
    control: Arc<SessionControl>,
    terminator: Arc<dyn Terminator>,
    batcher: OutputBatcher,
    watermarks: Watermarks,
    flow: FlowControl,
    flush_interval: Duration,
    close_grace: Duration,
    last_flush: Option<Instant>,
    /// Set once the session is closed. A closing session drains its stream
    /// regardless of flow control, so the stream's reader can never block
    /// forever on a queue nobody reads.
    closing: bool,
    /// File transfers, where the session can carry one.
    transfer: Option<transfer::Transfer>,
    agent_tap: AgentTap,
}

/// Where an agent's screen model's tap stands, for the pump.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgentTap {
    /// An agent's session holds its output until its screen model's tap is
    /// in, or [`AGENT_TAP_WAIT`] passed, or the session closed.
    Awaited,
    /// The tap came while a picture was being painted, so it heard only
    /// part of it: it gets the whole screen at the picture's end.
    Unpainted,
    /// Neither.
    Ready,
}

impl AgentTap {
    /// As a session starts: an agent's new session awaits its tap.
    const fn at_start(awaited: bool) -> Self {
        if awaited { Self::Awaited } else { Self::Ready }
    }
}

enum Step {
    Continue,
    /// More may be queued, and the rest of the session has its turn first.
    Yield,
    Stop(SessionEnd),
}

impl Pump {
    /// The view acked what it parsed: output resumes below the low mark,
    /// the desktop's backlog first.
    fn acked(&mut self) {
        let acked = std::mem::take(&mut lock(&self.control.acks).bytes);
        if self.flow.record_ack(acked) != FlowSignal::Resume {
            return;
        }
        debug!(id = %self.id, "output resumed");
        self.flush_desktop_backlog();
        if !self.flow.is_paused() {
            self.flush();
        }
    }

    /// How long a session that is closed may take to end.
    fn closing_wait(&self) -> Duration {
        if self.control.last_wait.load(Ordering::Acquire) {
            RELEASE_WAIT
        } else {
            self.close_grace
        }
    }

    fn begin_close(&mut self) {
        self.closing = true;
        if self.agent_tap == AgentTap::Awaited {
            self.agent_tap = AgentTap::Ready;
        }
        if let Some(reader) = lock(&self.control.tap.0).agent_reader.take() {
            reader.abort();
        }
        let preserve = self.control.preserve_recovery.load(Ordering::Acquire);
        self.terminator.close(preserve);
    }

    /// Runs until the stream ends, and says how it did.
    #[expect(
        clippy::too_many_lines,
        reason = "one select loop over the stream, view, timers and close"
    )]
    async fn run(&mut self) -> SessionEnd {
        // One timer, re-armed with `reset`, instead of a new future per loop.
        let timer = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(timer);
        let mut timer_armed = false;
        let mut grace_armed = false;
        let grace = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(grace);
        // While files come: nothing from the host for a while.
        let idle = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(idle);
        // An agent's session waits for its screen model's tap.
        let tap_wait = tokio::time::sleep(AGENT_TAP_WAIT);
        tokio::pin!(tap_wait);

        loop {
            let step = tokio::select! {
                biased;
                () = self.control.closed.notified(), if !self.closing => {
                    self.begin_close();
                    grace_armed = true;
                    grace.as_mut().reset(Instant::now() + self.closing_wait());
                    Step::Continue
                }
                () = self.control.agent_tap_set.notified() => {
                    self.agent_tap_set();
                    Step::Continue
                }
                () = &mut tap_wait, if self.agent_tap == AgentTap::Awaited => {
                    warn!(id = %self.id, "no screen model tap came; showing the output");
                    self.agent_tap = AgentTap::Ready;
                    Step::Continue
                }
                () = &mut grace, if self.closing && grace_armed => {
                    grace_armed = false;
                    self.terminator.kill();
                    if self.control.automatic_close.load(Ordering::Acquire)
                        || self.terminator.checking_survivor()
                    {
                        // The outcome owner stays until the real end or recovery.
                        warn!(id = %self.id, "close waits for its stream's outcome");
                        Step::Continue
                    } else {
                        warn!(id = %self.id, "stream ignored termination; killing it and releasing the session");
                        self.finish(SessionEnd::default())
                    }
                }
                () = self.control.view_gone.notified() => {
                    self.drop_gone_view();
                    Step::Continue
                }
                () = self.control.transfer_answered.notified(), if self.offered() => {
                    let shown = self.answer_transfer();
                    self.rearm(idle.as_mut());
                    self.after_transfer(shown);
                    Step::Continue
                }
                () = self.control.transfer_cancel.notified(), if self.transfer_busy() => {
                    let shown = self.cancel_transfer();
                    self.rearm(idle.as_mut());
                    self.after_transfer(shown);
                    Step::Continue
                }
                () = self.control.transfer_drained.notified(), if self.transfer_sending() => {
                    let shown = self.transfer.as_mut().map(transfer::Transfer::drained).unwrap_or_default();
                    self.rearm(idle.as_mut());
                    self.after_transfer(shown);
                    Step::Continue
                }
                () = &mut idle, if self.transfer_deadline().is_some() => {
                    let shown = self.transfer.as_mut().map(transfer::Transfer::timeout).unwrap_or_default();
                    self.rearm(idle.as_mut());
                    self.after_transfer(shown);
                    Step::Continue
                }
                Some(request) = self.view_requests.recv() => {
                    self.answer_view(request);
                    Step::Continue
                }
                () = self.control.acked.notified() => {
                    self.acked();
                    Step::Continue
                }
                () = self.control.reader_asked() => self.start_reader(),
                () = &mut timer, if timer_armed => {
                    timer_armed = false;
                    self.flush();
                    Step::Continue
                }
                // While paused, events stay in the bounded channel. The adapter's
                // reader then blocks, and the remote process blocks on its
                // terminal write.
                event = self.events.recv(), if self.accepting() && self.agent_tap != AgentTap::Awaited => {
                    let step = self.absorb_burst(event);
                    self.rearm(idle.as_mut());
                    if !matches!(step, Step::Stop(_)) && !self.batcher.is_empty() {
                        match self.flush_deadline() {
                            None => self.flush(),
                            Some(deadline) => {
                                timer.as_mut().reset(deadline);
                                timer_armed = true;
                            }
                        }
                    }
                    step
                }
            };
            match step {
                Step::Continue => {}
                Step::Yield => tokio::task::yield_now().await,
                Step::Stop(end) => return end,
            }
        }
    }

    /// Makes the reader the observer asked for, from the screen as it is now.
    fn start_reader(&mut self) -> Step {
        let Some(observed) = self.control.observed.clone() else {
            return Step::Continue;
        };
        // Half a picture is no screen: the request waits for its end.
        if lock(&self.control.screen).painting() {
            return Step::Continue;
        }
        let Some((number, make)) = observed.screen().take_wanted() else {
            return Step::Continue;
        };
        // The screen has every byte received, a batch not yet sent included:
        // it goes out first, so the reader hears none of it again.
        self.flush();
        let checkpoint = self.control.screen_after_input().checkpoint();
        // A screen the model cannot draw: the request is dropped with `make`.
        if let Ok(mut checkpoint) = checkpoint {
            checkpoint.restored_text = self.control.status.restored_text();
            observed.screen().install(number, make(checkpoint));
        }
        Step::Continue
    }

    /// Takes the user's answer to the offer: what the view shows next.
    fn answer_transfer(&mut self) -> Vec<u8> {
        let answer = lock(&self.control.transfer_answer).take();
        match (self.transfer.as_mut(), answer) {
            (Some(transfer), Some((offer, answer))) => transfer.answer(offer, answer),
            _ => Vec::new(),
        }
    }

    /// Stops the transfer the user cancelled, unless another one runs by now.
    fn cancel_transfer(&mut self) -> Vec<u8> {
        let asked = self.control.transfer_cancel_offer.load(Ordering::Relaxed);
        match self.transfer.as_mut() {
            Some(transfer) if transfer.offer() == asked => transfer.cancel(),
            _ => Vec::new(),
        }
    }

    fn accepting(&self) -> bool {
        self.closing
            || self.desktop_gapped
            || self.view.is_none()
            || !self.flow.is_paused()
            || self.can_buffer_desktop()
    }

    fn can_buffer_desktop(&self) -> bool {
        self.has_devices() && lock(&self.control.screen).can_buffer_desktop()
    }

    fn has_devices(&self) -> bool {
        lock(&self.control.screen).has_listeners()
            || self
                .control
                .device_output
                .get()
                .is_some_and(|sender| sender.receiver_count() != 0)
    }

    fn offered(&self) -> bool {
        self.transfer
            .as_ref()
            .is_some_and(transfer::Transfer::offered)
    }

    fn transfer_deadline(&self) -> Option<Duration> {
        self.transfer
            .as_ref()
            .and_then(transfer::Transfer::deadline)
    }

    /// Restarts the transfer's timer from now, while it has one; a send's
    /// is fixed by when the host last moved it on.
    fn rearm(&self, idle: std::pin::Pin<&mut tokio::time::Sleep>) {
        if let Some(at) = self.transfer.as_ref().and_then(transfer::Transfer::due) {
            idle.reset(Instant::from_std(at));
        } else if let Some(after) = self.transfer_deadline() {
            idle.reset(Instant::now() + after);
        }
    }

    fn transfer_sending(&self) -> bool {
        self.transfer
            .as_ref()
            .is_some_and(transfer::Transfer::sending)
    }

    fn transfer_busy(&self) -> bool {
        self.transfer.as_ref().is_some_and(transfer::Transfer::busy)
    }

    /// Shows what a transfer gave back, and says whether keys may go in.
    fn after_transfer(&mut self, shown: Vec<u8>) {
        if let Some(transfer) = &mut self.transfer {
            self.control
                .transfer_offer
                .store(transfer.offer(), Ordering::Relaxed);
            self.control
                .transfer_waiting
                .store(wants_code(transfer.waiting()), Ordering::Release);
            lock(&self.control.recent).transferring = transfer.busy();
            transfer.announce();
        }
        if !shown.is_empty() {
            self.show(shown);
            self.flush();
        }
    }

    /// Handles `first` and the events already queued behind it, so a burst
    /// of small reads becomes one batch instead of one IPC message per read.
    /// It stops after [`MAX_BURST`]: a stream nobody watches is never paused,
    /// and one that refills the queue as fast as it is read would keep every
    /// view and the close waiting.
    fn absorb_burst(&mut self, first: Option<TerminalEvent>) -> Step {
        let mut next = first;
        let mut left = MAX_BURST;
        let end = loop {
            left = left.saturating_sub(MIN_BURST_STEP);
            match next {
                Some(TerminalEvent::Output(chunk)) => {
                    left = left.saturating_sub(chunk.len());
                    self.control.status.live_output();
                    self.absorb_output(chunk);
                }
                Some(TerminalEvent::Exited { code, signal }) => {
                    // A process wait and its final read can queue in either order.
                    if self.meta.agent && !self.closing {
                        self.events.close();
                        while let Ok(event) = self.events.try_recv() {
                            self.terminator.taken();
                            let TerminalEvent::Output(chunk) = event else {
                                break;
                            };
                            self.control.status.live_output();
                            self.absorb_output(chunk);
                        }
                    }
                    break SessionEnd {
                        code,
                        signal,
                        lost: false,
                    };
                }
                Some(TerminalEvent::Lost) => {
                    break SessionEnd {
                        lost: true,
                        ..SessionEnd::default()
                    };
                }
                // In order with the output: the screen before it goes first.
                Some(TerminalEvent::Resized(size)) => self.screen_boundary(size),
                Some(TerminalEvent::Repaint(paint)) => self.repaint(paint),
                Some(TerminalEvent::Away(away)) => {
                    // What came before it is seen before it.
                    self.flush();
                    self.control.away.store(away, Ordering::Relaxed);
                    if let Some(observed) = &self.control.observed {
                        observed.link(!away);
                    }
                    // A password sent meanwhile may not have arrived.
                    self.control.filled_at.store(0, Ordering::Relaxed);
                    if let Some(view) = &self.view {
                        view.sink.send_away(away);
                    }
                }
                // No exit report (a close, or the stream is gone): the pane shows the session
                // as closed, as it did for an exit without a status.
                Some(TerminalEvent::Closed) => break SessionEnd::default(),
                None => return self.finish(SessionEnd::default()),
            }
            self.terminator.taken();
            if !self.accepting() {
                return Step::Continue;
            }
            if left == 0 {
                return Step::Yield;
            }
            next = match self.events.try_recv() {
                Ok(event) => Some(event),
                Err(TryRecvError::Empty) => return Step::Continue,
                Err(TryRecvError::Disconnected) => None,
            };
        };
        let step = self.finish(end);
        self.terminator.taken();
        step
    }

    /// Paints the screen model alone, and then the view from it. What a held
    /// session showed before is not new output: nothing that reacts to
    /// output, records it or counts it may see it. The observer takes the
    /// terminal's modes from it.
    fn repaint(&mut self, paint: Repaint) {
        if matches!(paint, Repaint::End { .. }) {
            // Output that came before the picture is older than its modes.
            self.flush();
        }
        if let Some(observed) = &self.control.observed {
            observed.repaint(&paint);
        }
        // The taps hear the picture as it comes; its end below, once the
        // records took its reports.
        if !matches!(paint, Repaint::End { .. }) {
            let taps = lock(&self.control.tap.0).all();
            for tap in taps.into_iter().flatten() {
                tap.repaint(&paint);
            }
        }
        match paint {
            Repaint::Start { fresh } => {
                self.flush();
                self.redrawn();
                self.control.status.repaint_start();
                // The view waits for the whole picture.
                self.desktop_gapped = true;
                lock(&self.control.screen).start_repaint(fresh);
                if let Some(reader) = self.control.screen_reader() {
                    reader.hold(ReaderHold::Repaint, true);
                }
            }
            Repaint::Rows(bytes) => {
                let mut screen = lock(&self.control.screen);
                for bytes in bytes.chunks(RECENT_OUTPUT) {
                    screen.paint_row(bytes);
                }
            }
            Repaint::Bytes(bytes) => {
                let text = self.control.observed.is_none();
                self.control.status.repaint(&bytes, text);
                lock(&self.control.screen).paint_screen(&bytes);
            }
            Repaint::End { same } => {
                // Output that came before the picture is read before it
                // takes the records' place.
                self.flush();
                self.redrawn();
                // A report cut off where output was lost is never finished;
                // with all of it here a split one still joins.
                if !same {
                    self.control.status.output_resumed();
                }
                // A registering agent either finds the changes pending or
                // is in this snapshot. Call the taps outside both locks.
                let (taps, notified) = {
                    let taps = lock(&self.control.tap.0);
                    (taps.all(), self.control.status.repaint_end())
                };
                if notified && let Some(observed) = &self.control.observed {
                    observed.reported();
                }
                // The picture's end first: a screen model reads the picture
                // before the reports it brought count. An agent's tap that
                // came during the picture missed its start, and hears the
                // whole screen once it is painted.
                let unpainted = self.agent_tap == AgentTap::Unpainted;
                if unpainted {
                    self.agent_tap = AgentTap::Ready;
                }
                let [recording, agent, outputs] = taps;
                let agent = agent.filter(|_| !unpainted);
                for tap in [recording, agent, outputs].into_iter().flatten() {
                    tap.repaint(&Repaint::End { same });
                    if notified {
                        tap.reported();
                    }
                }
                // The same picture again leaves the reader where it was; for
                // another one it stays held until it is replaced.
                if let Some(reader) = self.control.screen_reader() {
                    if same {
                        reader.hold(ReaderHold::Repaint, false);
                    } else {
                        reader.repainted();
                    }
                }
                self.drop_gone_view();
                let watched = self.view.is_some();
                let snapshot = {
                    let mut screen = lock(&self.control.screen);
                    let snapshot = screen.end_repaint(same, watched);
                    // Under the same lock: a write that finds the picture
                    // over finds the line it shows.
                    if !same {
                        self.pictured(&mut screen);
                    }
                    snapshot
                };
                if let (Some(observed), Ok(picture)) = (&self.control.observed, &snapshot) {
                    observed.restored_picture(picture);
                }
                if unpainted {
                    self.show_agent_the_screen();
                    self.report_pending();
                }
                // Without a view the next one asks for the picture itself.
                let _ = self.show_checkpoint(snapshot);
                // A reader asked for meanwhile starts from the whole picture.
                self.start_reader();
            }
        }
    }

    /// An agent's tap was set: it hears the screen, now or at the end of
    /// the picture being painted, then the changes the records hold.
    fn agent_tap_set(&mut self) {
        if lock(&self.control.screen).painting() {
            self.agent_tap = AgentTap::Unpainted;
        } else {
            self.agent_tap = AgentTap::Ready;
            self.show_agent_the_screen();
        }
        self.report_pending();
    }

    /// An agent's tap that was just set hears the whole screen as a
    /// picture, which carries the changes the records hold, so it reads a
    /// prompt the screen shows before any report and whether or not a
    /// restore painted the screen before it came. A screen the session
    /// cannot give is lost to it. A session that has shown nothing yet has
    /// nothing to give: its tap reads its first output as it comes.
    fn show_agent_the_screen(&self) {
        let blank = self.control.received.load(Ordering::Relaxed) == 0
            && lock(&self.control.recent).redrawn.is_none();
        let Some(agent) = lock(&self.control.tap.0).agent.clone().filter(|_| !blank) else {
            return;
        };
        let snapshot = lock(&self.control.screen).snapshot();
        match snapshot {
            Ok(snapshot) => {
                agent.repaint(&Repaint::Start { fresh: true });
                agent.repaint(&Repaint::Bytes(snapshot.contents.into_bytes()));
                agent.repaint(&Repaint::End { same: false });
            }
            Err(error) => {
                warn!(id = %self.id, %error, "the agent's tap cannot be given the screen");
                agent.missed();
            }
        }
    }

    /// An agent's tap was set: it hears the changes the records hold. Here,
    /// between batches, they are all of batches the tap did not hear; taken
    /// while a batch is tapped, its own changes would come before its bytes.
    fn report_pending(&self) {
        let agent = {
            let taps = lock(&self.control.tap.0);
            taps.agent
                .clone()
                .filter(|_| self.control.status.records().has_pending())
        };
        if let Some(agent) = agent {
            agent.reported();
        }
    }

    /// The screen changed by other than the output so far.
    fn redrawn(&self) {
        let mut recent = lock(&self.control.recent);
        recent.redrawn = Some(self.control.received.load(Ordering::Relaxed));
    }

    /// A picture showed a screen the output did not draw: what was decided on
    /// the line before it holds no more, and its cursor's row is the line.
    fn pictured(&self, screen: &mut screen::ScreenHistory) {
        let line = screen.cursor_line();
        let mut recent = lock(&self.control.recent);
        let at = self.control.received.load(Ordering::Relaxed);
        recent.pictured = Some((at, line.into_bytes()));
    }

    fn absorb_output(&mut self, chunk: Vec<u8>) {
        // A closed session keeps draining so the reader never blocks forever,
        // but once the view is behind, the rest is discarded: a process that
        // ignores hang-up must not flood the webview during the grace period.
        if self.closing && self.flow.is_paused() {
            return;
        }
        // A transfer's bytes go to the files, not to the view, the
        // recording, or the recent ring.
        let chunk = match self.transfer.as_mut() {
            Some(transfer) if !self.closing => {
                let shown = transfer.absorb(chunk);
                self.control
                    .transfer_offer
                    .store(transfer.offer(), Ordering::Relaxed);
                self.control
                    .transfer_waiting
                    .store(wants_code(transfer.waiting()), Ordering::Release);
                lock(&self.control.recent).transferring = transfer.busy();
                transfer.announce();
                shown
            }
            // Closing mid-transfer: the rest of the files goes nowhere.
            Some(transfer) if !transfer.idle() => return,
            _ => chunk,
        };
        self.show(chunk);
    }

    /// Output the view is to show: counted, kept in the recent ring, and
    /// batched.
    fn show(&mut self, chunk: Vec<u8>) {
        if chunk.is_empty() {
            return;
        }
        {
            // Counted under the ring's lock, so a reader of both sees the
            // same output.
            let mut recent = lock(&self.control.recent);
            self.control
                .received
                .fetch_add(chunk.len() as u64, Ordering::Relaxed);
            recent.push(&chunk);
            // Subscribe and snapshot under this same lock to avoid either losing
            // or replaying output arriving during attachment.
            if let Some(devices) = self.control.device_output.get()
                && devices.receiver_count() != 0
            {
                for frame in chunk.chunks(RECENT_OUTPUT) {
                    let _ = devices.send(Arc::from(frame));
                }
            }
        }
        {
            let mut screen = self.control.screen_after_input();
            for bytes in chunk.chunks(RECENT_OUTPUT) {
                screen.output(bytes);
            }
            let received = self.control.received.load(Ordering::Relaxed);
            self.control.drawn.store(received, Ordering::Relaxed);
        }
        if (!self.desktop_pending.is_empty() || !self.desktop_marks.is_empty())
            && !lock(&self.control.screen).available()
        {
            self.flush_desktop_backlog();
        }
        for batch in self.batcher.push(chunk) {
            self.deliver(batch);
        }
    }

    /// `None` means flush now: the last flush was long enough ago that this
    /// output is likely interactive, such as a keystroke echo.
    fn flush_deadline(&self) -> Option<Instant> {
        let last = self.last_flush?;
        let deadline = last + self.flush_interval;
        (deadline > Instant::now()).then_some(deadline)
    }

    fn flush(&mut self) {
        if let Some(batch) = self.batcher.take() {
            self.deliver(batch);
        }
    }

    /// What the view is about to get, for a recording, an agent pane's
    /// screen model and the keeping of commands' output. O(1) under the
    /// lock; the taps run outside it.
    fn tap(&self, batch: &[u8]) {
        // The records first: the screen model takes a batch's status changes
        // with the batch.
        let asked = match &self.control.observed {
            Some(observed) => observed.output(batch),
            None => self.control.status.output(batch),
        };
        let taps = lock(&self.control.tap.0).all();
        for tap in taps.into_iter().flatten() {
            tap.output(batch);
        }
        if let Some(reader) = self.control.screen_reader() {
            reader.output(batch);
        }
        if asked {
            self.answer_query();
        }
    }

    /// One answer for a batch that asked, never waiting: a program that
    /// does not read its input loses it.
    fn answer_query(&self) {
        if let Some(input) = self.queries.as_ref().and_then(mpsc::WeakSender::upgrade) {
            let _ = input.try_send(TerminalInput::Data(QUERY_ANSWER.to_vec()));
        }
    }

    fn deliver(&mut self, batch: Vec<u8>) {
        self.tap(&batch);
        let hold = self.flow.is_paused() && self.can_buffer_desktop() && self.view.is_some();
        if !hold && !self.desktop_gapped {
            // The last device may have left with output still held back, and
            // that goes first.
            self.flush_desktop_backlog();
        }
        let at = self.delivered;
        self.delivered += batch.len() as u64;
        if self.desktop_gapped {
            return;
        }
        let len = batch.len();
        self.last_flush = Some(Instant::now());
        if hold {
            // A delayed ACK must not disconnect a healthy desktop. Bound the extra
            // copy independently of the device stream.
            if len <= RECENT_OUTPUT.saturating_sub(self.desktop_pending.len()) {
                self.desktop_pending.extend_from_slice(&batch);
            } else {
                self.desktop_gap();
            }
            return;
        }
        self.send_desktop(at, batch);
    }

    fn screen_boundary(&mut self, size: TerminalSize) {
        self.flush();
        // Flush before moving to packed storage, whose ability to recover
        // now depends on the contents of both screens.
        if !lock(&self.control.screen).fits_both_buffers(size) {
            if self.desktop_gapped {
                let _ = self.recover_desktop();
            }
            self.flush_desktop_backlog();
        }
        let resized = lock(&self.control.screen).size() != size;
        lock(&self.control.screen).resize(size);
        // A blank screen is the same at any size.
        if resized && self.control.received.load(Ordering::Relaxed) > 0 {
            self.redrawn();
        }
        {
            let mut desktop = lock(&self.control.desktop);
            desktop.grid = size;
            if let Some(sender) = &desktop.observer {
                sender.send_modify(|state| state.2 = size);
            }
        }
        self.control.notify_resize(size);
        if self.desktop_gapped || self.view.is_none() {
            return;
        }
        if self.desktop_pending.is_empty()
            && self.desktop_marks.is_empty()
            && !(self.flow.is_paused() && self.can_buffer_desktop())
        {
            if let Some(view) = &self.view {
                view.sink.send_grid(size);
            }
        } else if self.desktop_marks.len() == MAX_DESKTOP_MARKS {
            self.desktop_gap();
        } else {
            // A shrink can clamp the cursor even when the next frame grows the
            // screen before another byte arrives. Keep both at this byte offset.
            self.desktop_marks.push((self.desktop_pending.len(), size));
        }
    }

    fn desktop_gap(&mut self) {
        self.desktop_gapped = true;
        if let Some(view) = &self.view {
            view.sink.send_gap();
        }
        self.desktop_pending.clear();
        self.desktop_marks.clear();
    }

    fn recover_desktop(&mut self) -> Result<(), SessionError> {
        let snapshot = lock(&self.control.screen).snapshot();
        self.show_checkpoint(snapshot)
    }

    fn show_checkpoint(
        &mut self,
        snapshot: Result<ScreenSnapshot, SessionError>,
    ) -> Result<(), SessionError> {
        let Ok(snapshot) = snapshot else {
            // A local view can explicitly resume with future output after a
            // refused checkpoint. A healthy desktop keeps its pending bytes.
            self.desktop_gapped = false;
            return Err(SessionError::ScreenCheckpointUnavailable);
        };
        // show() already included even an unflushed batch in this checkpoint.
        // Taps still see the batch once, while the gapped sink skips it.
        self.desktop_gapped = true;
        self.flush();
        self.desktop_pending.clear();
        self.desktop_marks.clear();
        if let Some(view) = &self.view {
            self.desktop_gapped = !view.sink.send_screen(self.delivered, snapshot);
        }
        if self.desktop_gapped {
            Err(SessionError::NotFound(self.id))
        } else {
            Ok(())
        }
    }

    fn flush_desktop_backlog(&mut self) {
        if self.desktop_pending.is_empty() && self.desktop_marks.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.desktop_pending);
        // What is held back is always the end of what was delivered.
        let first = self.delivered - bytes.len() as u64;
        let mut start = 0;
        for (at, size) in std::mem::take(&mut self.desktop_marks) {
            if at != start {
                self.send_desktop(first + start as u64, bytes[start..at].to_vec());
            }
            if let Some(view) = &self.view {
                view.sink.send_grid(size);
            }
            start = at;
        }
        if start < bytes.len() {
            self.send_desktop(first + start as u64, bytes[start..].to_vec());
        }
    }

    /// Sends the view the batch whose first byte is at offset `at`.
    fn send_desktop(&mut self, at: u64, batch: Vec<u8>) {
        let len = batch.len();
        let Some(view) = &self.view else {
            return;
        };
        if view.sink.send_output(at, batch).is_err() {
            debug!(id = %self.id, "the view's channel closed; the session goes on unwatched");
            self.drop_view();
            return;
        }
        if self.flow.record_sent(len) == FlowSignal::Pause {
            debug!(id = %self.id, in_flight = self.flow.in_flight(), "output paused");
        }
    }

    async fn drain_agent(&mut self) {
        let (agent, reader) = {
            let mut taps = lock(&self.control.tap.0);
            let Some(reader) = taps.agent_reader.take() else {
                return;
            };
            (taps.agent.take(), reader)
        };
        // Ending the tap closes its worker's queue. Only the worker can
        // close the signal channel, after its last send has room.
        if let Some(agent) = agent {
            if self.control.status.records().has_pending() {
                agent.reported();
            }
            agent.end();
        }
        let _ = reader.await;
    }

    /// The stream ended: the view gets the rest of the output and how.
    fn finish(&mut self, end: SessionEnd) -> Step {
        self.flush_output();
        if self.terminator.recovery().is_none()
            && let Some(view) = &self.view
        {
            end.report(&*view.sink);
        }
        Step::Stop(end)
    }

    fn flush_output(&mut self) {
        if self.desktop_gapped {
            self.flush();
            return;
        }
        self.flush_desktop_backlog();
        if let Some(batch) = self.batcher.take() {
            self.tap(&batch);
            let at = self.delivered;
            self.delivered += batch.len() as u64;
            self.send_desktop(at, batch);
        }
    }
}

mod screen;
pub use screen::{ScreenAbove, ScreenFrame, ScreenSnapshot};
mod shell;
pub use shell::{ShellMark, ShellState};
mod view;
use view::{Acks, EndedSessions, View, ViewRequest};
pub use view::{AttachedView, FIRST_VIEW, SessionEnd, SessionSummary};

impl SessionManager {
    pub(crate) fn subscribe_screen(
        &self,
        id: SessionId,
    ) -> Result<(ScreenSnapshot, broadcast::Receiver<ScreenFrame>), SessionError> {
        let control = self.control(id)?;
        let subscription = lock(&control.screen).subscribe()?;
        control.acked.notify_one();
        Ok(subscription)
    }
}

mod device;
pub use device::{DeviceAccess, DeviceAuthorizer, DeviceSession, DeviceSessionError};
mod transfer;

#[cfg(test)]
mod tests;

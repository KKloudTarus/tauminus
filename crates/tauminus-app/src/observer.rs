// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Passive observation of agent CLIs started by hand in ordinary terminals
//! (ADR 0051, issue #1044).
//!
//! [`ObservationHub`] holds the observer's runs and is their one path out.
//! The producer, the observer that schedules [`ForegroundProbe`] reads and
//! follows session lifecycles (#1046), changes runs through
//! [`ObservationHub::batch`]. The consumer, the desktop's IPC and store
//! (#1047), reads them through the [`Observations`] port. Nothing here
//! reads a process or a stream.
//!
//! [`ForegroundProbe`]: crate::ports::ForegroundProbe
//!
//! # A run and its row
//!
//! A run is one verified agent process in one pane. The hub gives it an
//! [`ObservationId`] that lasts while the same process stays in the pane,
//! through stale periods and a rebind to a new session. Its row,
//! [`Observation`], carries the pane's session, the current
//! [`RunGeneration`], the CLI's opaque id, the activity fields and a
//! revision. No row carries a process id, path, argument, environment,
//! transcript or message: the types have no field for them, and the
//! [`ProcessIdentity`] the hub keeps to tell runs apart never leaves it.
//! Rows are ephemeral and never stored.
//!
//! An observation id is not a managed agent key and grants nothing: a run
//! supports focus, a seen mark and the explanation of its source only (ADR 0051).
//!
//! # Runs known by their reports alone
//!
//! A pane whose process cannot be read (SSH, WSL, macOS) is claimed with
//! [`ObservationHub::claim_reports`]. Its OSC 7501 reports are the only
//! evidence: one naming a catalog product opens a run
//! ([`Batch::followed_report`]), the same product continues it and another
//! replaces it. A pane is one kind for life, so such a run and a run with a
//! verified process never replace each other. The view is told the legacy
//! claim, and keeps the path it had.
//!
//! # Generations
//!
//! Each claimed pane has a generation. The hub allocates a new one, above
//! every earlier one, on reset or run replacement ([`Batch::advance`]), a
//! verified exit ([`Batch::exited`]), also of a candidate not yet bound,
//! and a rebind ([`Batch::rebind`]); ending the session drops the pane. A
//! report or exit issued under an older generation is rejected as
//! [`Rejected::StaleGeneration`], so a late read, timer, exit callback or
//! activity report cannot bring back a run, or a candidate, the pane has
//! left.
//!
//! # Stream semantics
//!
//! 1. A consumer subscribes first and then takes a snapshot. The snapshot's
//!    watermark is the sequence number of the last change it includes.
//! 2. Changes are numbered from 1 with no holes. The consumer drops a change
//!    at or below its watermark (already in its snapshot, or a duplicate)
//!    and applies the next one.
//! 3. A batch is coalesced before numbering: each run it touched yields at
//!    most one change, and a run whose row ends as it began yields none.
//!    Removals come before upserts, so a pane never shows two runs.
//! 4. A revision counts the upserts of one observation id, from 1.
//! 5. Each subscriber has a bounded queue ([`STREAM_CAPACITY`]). The producer
//!    never waits for a consumer: a subscriber that falls behind gets
//!    [`StreamItem::Gap`], and a change numbered above its watermark plus
//!    one means the same. Either way it takes a new snapshot and goes on.
//! 6. Dropping an [`ObservationStream`] unsubscribes. Waiting on
//!    [`ObservationStream::next`] is cancel-safe: a cancelled wait loses no
//!    change.
//!
//! [`ObservationMirror`] is the reference consumer.
//!
//! # Badges
//!
//! A product whose adapter is not verified yet is recognized only:
//! [`Batch::recognize`] gives its pane a badge, a [`CliId`] with no run, no
//! observation id, no activity and no grant. A pane shows a run or a badge,
//! never both: a report clears the badge, and a new generation, a rebind or
//! the session's end drops it. Badges travel in the same numbered stream
//! ([`ChangeKind::Badge`]), after removals and before upserts, and in the
//! snapshot.
//!
//! # Managed precedence
//!
//! A pane that runs a managed agent (a New Agent launch, ADR 0036) belongs
//! to the managed path. The match is exact: the same session, never a label,
//! title, working folder or process id. The attach path knows it before the
//! session's handle exists ([`PaneAttach::managed`]), so such a pane is
//! claimed [`DetectorClaim::Managed`] from the start and never has a run.
//! A later takeover of a claimed pane uses [`Batch::mark_managed`], which
//! removes the pane's run in the same batch and refuses every later report
//! for that session.
//!
//! # The composition switch and the ownership handshake
//!
//! [`ObserverMode`] is the one internal switch: a constant in the desktop's
//! composition root, never a user setting. Each pane uses one detector,
//! decided by [`ObservationHub::claim`] in the backend's attach path, before
//! the session's handle reaches the view, which gets the claim with the
//! handle (or reads it with [`Observations::detector`]):
//!
//! - [`DetectorClaim::Observer`]: the hub owns the pane. The view must not
//!   start its legacy `ForegroundWatch`.
//! - [`DetectorClaim::Legacy`]: the switch is off, the backend is
//!   unsupported, or the stream has no probe root (a serial line, an SSH or
//!   WSL shell behind a local PTY); the reason says which. The view keeps
//!   the original foreground path. The hub holds no row for the pane.
//! - [`DetectorClaim::Managed`]: the managed path owns the pane and marks
//!   it; the view starts neither detector.
//!
//! The hub records every claim until the session ends, so a pane never
//! moves from the legacy path to the observer while it lives: a backend
//! registered after a pane claimed [`DetectorClaim::Legacy`] does not take
//! it over. The only move is to [`DetectorClaim::Managed`], which removes
//! the observed run. Each backend is registered once, before its sessions
//! attach ([`ObservationHub::register_backend`]). Because the claim happens
//! in the attach path, no claim can arrive after its session ended.
//! [`ObservationHub::release`] runs at every session end (for a dropped
//! connection, when its reconnect window passes, below), whatever the claim
//! was: it forgets the claim, the pane's run and a managed mark. The
//! producer drops its exit wait first.
//!
//! A reconnect keeps a run only through [`Batch::rebind`], which needs the
//! old session still claimed. So the end path of a session whose
//! connection dropped (not one the user closed) marks its run stale and
//! holds the claim for a bounded reconnect window, chosen by #1046; the
//! attach path then rebinds the new session instead of claiming it. When
//! the window passes, the end path releases the old session. When a rebind
//! is refused, the attach path releases the old session, if it has not, and
//! claims the new one, so every attached session has a claim.
//!
//! Rolling back is starting with [`ObserverMode::Legacy`]: no pane is
//! claimed, no mark is kept, no row exists, and sessions, settings and
//! grants are untouched.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tauminus_domain::agent_gate::{self, Refusal};
use tauminus_domain::agent_product::AgentProduct;
use tauminus_domain::agent_status::{
    Activity, AgentState, Evidence, HostTime, InputKind, ScreenReport, Source, Stamp, TurnResult,
    result_unseen,
};
use tauminus_domain::osc_status::{AgentQuestion, StatusReport, StatusState};
use tauminus_domain::{HostRef, SessionId};
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::{RecvError, TryRecvError};

use crate::ports::{
    CliId, Clock as _, ObserverCapability, PaneBinding, ProbeRoot, ProcessIdentity, RuleRef,
    RunGeneration, SystemClock, UnsupportedReason,
};

pub mod driver;
pub mod engine;
#[cfg(any(test, feature = "testing"))]
pub mod fake;
pub mod feed;
#[cfg(test)]
mod tests;

/// Changes a subscriber may fall behind by before it gets a gap.
pub const STREAM_CAPACITY: usize = 256;

/// The one internal composition switch (see the module documentation): a
/// constant in the composition root, never a user setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ObserverMode {
    /// The original foreground path for every pane; the hub claims none.
    Legacy,
    /// The hub claims every pane on a supported backend.
    Passive,
}

/// Which detector owns a pane, decided once when its session attaches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DetectorClaim {
    /// The observer owns the pane, starting at this generation.
    Observer { generation: RunGeneration },
    /// The original foreground path owns the pane.
    Legacy(UnsupportedReason),
    /// The managed agent path owns the pane.
    Managed,
}

/// What the attach path knows of a session when it claims, or rebinds, its
/// pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneAttach {
    pub binding: PaneBinding,
    /// The stream's probe root ([`Terminator::probe_root`]). `None` when the
    /// stream's adapter has no probe, or minted no root because the shell's
    /// processes are not this machine's to read (a WSL distro, or SSH
    /// behind a local PTY): the pane stays on the legacy path.
    ///
    /// [`Terminator::probe_root`]: crate::ports::Terminator::probe_root
    pub root: Option<ProbeRoot>,
    /// The session runs a managed agent (its launch was a New Agent launch):
    /// the managed path owns the pane from the start.
    pub managed: bool,
}

/// Names one observed run. Opaque, never reused in a process, and unrelated
/// to managed agent keys and grants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ObservationId(u64);

impl ObservationId {
    /// The id the view names back; a number no run has names nothing.
    pub const fn new(id: u64) -> Self {
        Self(id)
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

/// What the producer knows of a run: bounded metadata only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunStatus {
    pub cli: CliId,
    pub activity: Activity,
    pub input_kind: Option<InputKind>,
    pub result: Option<TurnResult>,
    /// Counts the turn ends that changed the status, as
    /// [`AgentState::result_serial`].
    pub result_serial: u64,
    pub source: Option<Source>,
    /// The screen rule behind a [`Source::Screen`] status.
    pub rule: Option<RuleRef>,
    /// The run is kept through a transient read failure, a failed exit
    /// registration or a disconnect, and may have ended.
    pub stale: bool,
}

impl RunStatus {
    /// A run just found: present, activity not known.
    pub const fn found(cli: CliId) -> Self {
        Self {
            cli,
            activity: Activity::Unknown,
            input_kind: None,
            result: None,
            result_serial: 0,
            source: None,
            rule: None,
            stale: false,
        }
    }
}

/// One observed run as consumers see it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub id: ObservationId,
    pub session: SessionId,
    pub generation: RunGeneration,
    /// Stable chronological sort key, compared lexically: set once when the
    /// run is created and never changed.
    pub start_order: String,
    pub status: RunStatus,
    /// The result serial this device last showed.
    pub seen_serial: u64,
    /// Counts the requests of the run, reported or read from its screen, so
    /// two of one kind read apart. No view carries it.
    pub request: u64,
    /// The request and result serial the run showed when the restore of its
    /// terminal from before this run of the app ended: old news, which no
    /// notice tells. No view carries it.
    pub restored: Option<(u64, u64)>,
    pub revision: u64,
}

impl Observation {
    /// Whether this device has not seen the run's result.
    pub fn unseen(&self) -> bool {
        result_unseen(
            self.status.result,
            self.status.result_serial,
            self.seen_serial,
        )
    }
}

/// One numbered change.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationChange {
    pub seq: u64,
    pub kind: ChangeKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeKind {
    Upsert(Observation),
    Removed(ObservationId),
    /// The pane's badge is now `cli`; `None` removes it.
    Badge {
        session: SessionId,
        cli: Option<CliId>,
    },
}

/// A product recognized in a pane whose adapter is not verified: a badge,
/// never a run (see the module documentation).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaneBadge {
    pub session: SessionId,
    pub cli: CliId,
}

/// Every live row and badge, and the number of the last change they
/// include.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObservationSnapshot {
    pub watermark: u64,
    /// Ordered by observation id.
    pub rows: Vec<Observation>,
    /// Ordered by session.
    pub badges: Vec<PaneBadge>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[expect(
    clippy::large_enum_variant,
    reason = "an item lives until its caller matches it; a box would allocate for every change"
)]
pub enum StreamItem {
    Change(ObservationChange),
    /// Changes were lost: take a new snapshot.
    Gap,
}

/// A subscription. Dropping it unsubscribes.
#[derive(Debug)]
pub struct ObservationStream(broadcast::Receiver<ObservationChange>);

impl ObservationStream {
    /// The next item, or `None` once the hub is gone. Cancel-safe.
    pub async fn next(&mut self) -> Option<StreamItem> {
        match self.0.recv().await {
            Ok(change) => Some(StreamItem::Change(change)),
            Err(RecvError::Lagged(_)) => Some(StreamItem::Gap),
            Err(RecvError::Closed) => None,
        }
    }

    /// The next item if one is waiting.
    pub fn try_next(&mut self) -> Option<StreamItem> {
        match self.0.try_recv() {
            Ok(change) => Some(StreamItem::Change(change)),
            Err(TryRecvError::Lagged(_)) => Some(StreamItem::Gap),
            Err(TryRecvError::Empty | TryRecvError::Closed) => None,
        }
    }
}

/// The application port the desktop's IPC and store read (ADR 0051). The one
/// thing a consumer writes is a seen mark. [`ObservationHub`] implements it;
/// the producer (#1046) drives the hub through its own methods.
pub trait Observations: Send + Sync + 'static {
    /// Whether runs on `host` can be observed at all. Never a row.
    fn capability(&self, host: &HostRef) -> ObserverCapability;

    /// The claim recorded for `session`; `None` before its attach claimed it
    /// or after it ended.
    ///
    /// With the switch off ([`ObserverMode::Legacy`]) nothing is recorded
    /// and every pane is the legacy path's, so this returns
    /// `Some(DetectorClaim::Legacy(UnsupportedReason::Disabled))` for any
    /// session id, also one never attached or already ended.
    fn detector(&self, session: SessionId) -> Option<DetectorClaim>;

    /// Subscribe before taking the snapshot.
    fn subscribe(&self) -> ObservationStream;

    fn snapshot(&self) -> ObservationSnapshot;

    /// This device showed the result numbered `serial` of run `id`; see
    /// [`Batch::seen`].
    fn seen(&self, id: ObservationId, serial: u64) -> Option<SessionId>;
}

/// A shared hub is read the same way.
impl<T: Observations + ?Sized> Observations for Arc<T> {
    fn capability(&self, host: &HostRef) -> ObserverCapability {
        (**self).capability(host)
    }

    fn detector(&self, session: SessionId) -> Option<DetectorClaim> {
        (**self).detector(session)
    }

    fn subscribe(&self) -> ObservationStream {
        (**self).subscribe()
    }

    fn snapshot(&self) -> ObservationSnapshot {
        (**self).snapshot()
    }

    fn seen(&self, id: ObservationId, serial: u64) -> Option<SessionId> {
        (**self).seen(id, serial)
    }
}

/// Why the hub refused a producer's change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rejected {
    /// The session is not claimed by the observer, or has ended.
    UnknownSession,
    /// The session belongs to a managed agent.
    Managed,
    /// The pane has moved to a newer generation.
    StaleGeneration,
    /// The pane's run is another process: advance the generation first.
    IdentityChanged,
    /// A rebind's target session is claimed already.
    SessionTaken,
    /// A rebind's target is on another host.
    OtherHost,
    /// A rebind's target session has no probe root.
    Unobservable,
    /// The pane has a run: a badge shows only where no run does.
    HasRun,
    /// The pane has no run: a report before one is found binds nothing.
    NoRun,
    /// A status report of a child record, or one whose `app` is missing or
    /// is not the run's product, or, with no run, a catalog product.
    Unbound,
    /// A report-only change for a pane with a probe root, or a process
    /// change for one without.
    OtherKind,
}

/// What a [`Batch::rebind`] left the pane with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rebound {
    /// The pane's new generation.
    pub generation: RunGeneration,
    /// Whether the run was kept, stale, for the producer to verify again.
    pub kept: bool,
}

/// The observer's runs and their stream (see the module documentation).
pub struct ObservationHub {
    mode: ObserverMode,
    state: Mutex<HubState>,
    changes: broadcast::Sender<ObservationChange>,
    clock: Arc<dyn Fn() -> HostTime + Send + Sync>,
}

#[derive(Default)]
struct HubState {
    capabilities: HashMap<HostRef, ObserverCapability>,
    /// Sessions claimed by the legacy path, and why.
    legacy: HashMap<SessionId, UnsupportedReason>,
    last_generation: u64,
    last_observation: u64,
    seq: u64,
    panes: HashMap<SessionId, Pane>,
    managed: HashSet<SessionId>,
    /// Which session holds each live run.
    runs: HashMap<ObservationId, SessionId>,
    published: BTreeMap<ObservationId, Observation>,
    published_badges: BTreeMap<SessionId, CliId>,
}

struct Pane {
    binding: PaneBinding,
    generation: RunGeneration,
    run: Option<Run>,
    badge: Option<CliId>,
    /// Claimed with no process to read: its reports alone make its runs.
    reports: bool,
}

struct Run {
    id: ObservationId,
    /// `None` for a run known by its reports alone.
    process: Option<ProcessIdentity>,
    /// See [`Observation::start_order`].
    start_order: String,
    status: RunStatus,
    /// The result serial this device last showed; 0 until it showed one.
    seen: u64,
    /// The status machine its activity evidence went through; `None` until
    /// the first report.
    state: Option<AgentState>,
    /// See [`Observation::request`].
    request: u64,
    /// See [`Observation::restored`].
    restored: Option<(u64, u64)>,
    /// Stands for the last question asked; the feed keeps no text of it.
    question: Option<AgentQuestion>,
}

/// This computer's wall clock, for the start order of a new run.
fn wall_time() -> HostTime {
    HostTime(SystemClock.unix_ms())
}

impl ObservationHub {
    pub fn new(mode: ObserverMode) -> Self {
        Self::with_capacity(mode, STREAM_CAPACITY)
    }

    /// A hub whose subscribers may fall `capacity` changes behind.
    pub fn with_capacity(mode: ObserverMode, capacity: usize) -> Self {
        Self::with_clock_and_capacity(mode, capacity, wall_time)
    }

    /// A hub that reads `clock` when it creates an observed run, for the
    /// same host clock and format as managed registration.
    pub fn with_clock(
        mode: ObserverMode,
        clock: impl Fn() -> HostTime + Send + Sync + 'static,
    ) -> Self {
        Self::with_clock_and_capacity(mode, STREAM_CAPACITY, clock)
    }

    fn with_clock_and_capacity(
        mode: ObserverMode,
        capacity: usize,
        clock: impl Fn() -> HostTime + Send + Sync + 'static,
    ) -> Self {
        let (changes, _) = broadcast::channel(capacity.max(1));
        Self {
            mode,
            state: Mutex::new(HubState::default()),
            changes,
            clock: Arc::new(clock),
        }
    }

    /// Records what the backend for `host` can do, from its probe's
    /// [`capability`](crate::ports::ForegroundProbe::capability). Once per
    /// host, before its sessions attach: a capability is constant for the
    /// probe's life, so a second registration is refused (`false`) and no
    /// claim already made changes. [`UnsupportedReason::Disabled`] is the
    /// switch's, never a probe's, and is refused too.
    pub fn register_backend(&self, host: HostRef, capability: ObserverCapability) -> bool {
        let mut state = self.lock();
        if state.capabilities.contains_key(&host)
            || capability == ObserverCapability::Unsupported(UnsupportedReason::Disabled)
        {
            return false;
        }
        state.capabilities.insert(host, capability);
        true
    }

    /// Decides which detector owns a pane whose session is attaching, and
    /// records it until [`ObservationHub::release`]. Claiming a session again
    /// returns the recorded claim.
    ///
    /// In order: the switch off gives [`DetectorClaim::Legacy`] with
    /// [`UnsupportedReason::Disabled`] and records nothing; a managed
    /// session is [`DetectorClaim::Managed`]; an unsupported backend gives
    /// its reason; a stream with no probe root gives
    /// [`UnsupportedReason::Remote`]; anything else is the observer's.
    pub fn claim(&self, attach: PaneAttach) -> DetectorClaim {
        // The switch comes first: with it off, every pane behaves as before
        // and nothing is recorded.
        if self.mode == ObserverMode::Legacy {
            return DetectorClaim::Legacy(UnsupportedReason::Disabled);
        }
        let PaneAttach {
            binding,
            root,
            managed,
        } = attach;
        let mut state = self.lock();
        if let Some(claim) = state.recorded(binding.session) {
            return claim;
        }
        if managed {
            state.managed.insert(binding.session);
            return DetectorClaim::Managed;
        }
        let reason = match state.capability(&binding.host) {
            ObserverCapability::Unsupported(reason) => Some(reason),
            ObserverCapability::Supported => root.is_none().then_some(UnsupportedReason::Remote),
        };
        if let Some(reason) = reason {
            state.legacy.insert(binding.session, reason);
            return DetectorClaim::Legacy(reason);
        }
        DetectorClaim::Observer {
            generation: state.open_pane(binding, false),
        }
    }

    /// Claims a pane whose process cannot be read (#1184): its reports are
    /// its only evidence. The recorded claim is [`DetectorClaim::Legacy`],
    /// so the view keeps the path it had. `None` with the switch off, for a
    /// managed session and for a pane claimed with a probe root.
    pub fn claim_reports(&self, binding: PaneBinding, managed: bool) -> Option<RunGeneration> {
        if self.mode == ObserverMode::Legacy {
            return None;
        }
        let mut state = self.lock();
        let session = binding.session;
        if state.recorded(session).is_none() {
            if managed {
                state.managed.insert(session);
                return None;
            }
            let reason = match state.capability(&binding.host) {
                ObserverCapability::Unsupported(reason) => reason,
                ObserverCapability::Supported => UnsupportedReason::Remote,
            };
            state.legacy.insert(session, reason);
            return Some(state.open_pane(binding, true));
        }
        let pane = state.panes.get(&session).filter(|pane| pane.reports);
        pane.map(|pane| pane.generation)
    }

    /// The session ended, whatever its claim: forget the claim, the pane's
    /// run and any managed mark. The producer drops its exit wait first.
    pub fn release(&self, session: SessionId) {
        self.batch(|batch| batch.end(session));
    }

    /// Whether automatic input may go into what `session` shows now. A pane
    /// with no run and no badge is a plain terminal. O(1), and never blocks
    /// on more than the hub's own lock.
    ///
    /// # Errors
    /// What [`agent_gate::check_observed`] refuses. An Unknown run that is last
    /// known only may be a job stopped behind the shell's prompt: it holds
    /// nothing back.
    pub fn gate_input(&self, session: SessionId) -> Result<(), Refusal> {
        let state = self.lock();
        let Some(pane) = state.panes.get(&session) else {
            return Ok(());
        };
        let Some(run) = &pane.run else {
            // A product in front with no row: its first question may show
            // before anything makes it a run.
            return match pane.badge {
                Some(_) => Err(Refusal::Unknown),
                None => Ok(()),
            };
        };
        let verdict = run
            .state
            .as_ref()
            .map_or(Err(Refusal::Unknown), agent_gate::check_observed);
        match verdict {
            Err(Refusal::Unknown) if run.status.stale => Ok(()),
            verdict => verdict,
        }
    }

    /// Applies the producer's changes atomically and publishes them as one
    /// coalesced, numbered batch. Holds the hub's lock while `f` runs: `f`
    /// must not block or call back into the hub.
    ///
    /// The batch publishes when it is dropped, also when `f` panics, so the
    /// published rows never disagree with the runs.
    pub fn batch<T>(&self, f: impl FnOnce(&mut Batch<'_>) -> T) -> T {
        let mut state = self.lock();
        let mut batch = Batch {
            mode: self.mode,
            state: &mut state,
            touched: BTreeSet::new(),
            badges: BTreeSet::new(),
            changes: &self.changes,
            clock: self.clock.as_ref(),
        };
        f(&mut batch)
    }

    /// Panes, legacy claims, managed marks, live runs, published rows and
    /// published badges: all zero once every session has been released.
    #[cfg(test)]
    fn sizes(&self) -> [usize; 6] {
        let state = self.lock();
        [
            state.panes.len(),
            state.legacy.len(),
            state.managed.len(),
            state.runs.len(),
            state.published.len(),
            state.published_badges.len(),
        ]
    }

    /// Live subscriptions, for tests of their cleanup.
    #[cfg(any(test, feature = "testing"))]
    pub fn subscribers(&self) -> usize {
        self.changes.receiver_count()
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Shows counts only, so no log carries a run's details.
/// Never waits for the lock, so formatting the hub inside a batch cannot
/// deadlock.
impl fmt::Debug for ObservationHub {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = f.debug_struct("ObservationHub");
        out.field("mode", &self.mode);
        if let Ok(state) = self.state.try_lock() {
            out.field("panes", &state.panes.len())
                .field("runs", &state.runs.len())
                .field("seq", &state.seq);
        }
        out.finish_non_exhaustive()
    }
}

impl HubState {
    fn capability(&self, host: &HostRef) -> ObserverCapability {
        self.capabilities
            .get(host)
            .copied()
            .unwrap_or(ObserverCapability::Unsupported(match host {
                HostRef::Local => UnsupportedReason::Platform,
                HostRef::Saved(_) => UnsupportedReason::Remote,
            }))
    }

    fn open_pane(&mut self, binding: PaneBinding, reports: bool) -> RunGeneration {
        self.last_generation += 1;
        let generation = RunGeneration::new(self.last_generation);
        self.panes.insert(
            binding.session,
            Pane {
                binding,
                generation,
                run: None,
                badge: None,
                reports,
            },
        );
        generation
    }

    fn recorded(&self, session: SessionId) -> Option<DetectorClaim> {
        if self.managed.contains(&session) {
            Some(DetectorClaim::Managed)
        } else if let Some(&reason) = self.legacy.get(&session) {
            Some(DetectorClaim::Legacy(reason))
        } else {
            self.panes
                .get(&session)
                .map(|pane| DetectorClaim::Observer {
                    generation: pane.generation,
                })
        }
    }
}

impl Observations for ObservationHub {
    fn capability(&self, host: &HostRef) -> ObserverCapability {
        if self.mode == ObserverMode::Legacy {
            return ObserverCapability::Unsupported(UnsupportedReason::Disabled);
        }
        self.lock().capability(host)
    }

    fn detector(&self, session: SessionId) -> Option<DetectorClaim> {
        if self.mode == ObserverMode::Legacy {
            return Some(DetectorClaim::Legacy(UnsupportedReason::Disabled));
        }
        self.lock().recorded(session)
    }

    fn seen(&self, id: ObservationId, serial: u64) -> Option<SessionId> {
        self.batch(|batch| batch.seen(id, serial))
    }

    fn subscribe(&self) -> ObservationStream {
        // Under the lock, so the subscription and a later snapshot agree.
        let _state = self.lock();
        ObservationStream(self.changes.subscribe())
    }

    fn snapshot(&self) -> ObservationSnapshot {
        let state = self.lock();
        ObservationSnapshot {
            watermark: state.seq,
            rows: state.published.values().cloned().collect(),
            badges: state
                .published_badges
                .iter()
                .map(|(&session, cli)| PaneBadge {
                    session,
                    cli: cli.clone(),
                })
                .collect(),
        }
    }
}

/// The producer's changes inside one [`ObservationHub::batch`].
pub struct Batch<'a> {
    mode: ObserverMode,
    state: &'a mut HubState,
    touched: BTreeSet<ObservationId>,
    /// Sessions whose badge may have changed.
    badges: BTreeSet<SessionId>,
    changes: &'a broadcast::Sender<ObservationChange>,
    clock: &'a (dyn Fn() -> HostTime + Send + Sync),
}

impl Drop for Batch<'_> {
    fn drop(&mut self) {
        publish(self.state, &self.touched, &self.badges, self.changes);
    }
}

impl fmt::Debug for Batch<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Batch")
            .field("touched", &self.touched.len())
            .finish_non_exhaustive()
    }
}

impl Batch<'_> {
    /// Reports what a verified process in the pane does now. The first
    /// report for a pane's generation starts its run.
    ///
    /// # Errors
    /// [`Rejected`] when the session is not the observer's, the generation
    /// is old, or the pane's run is another process.
    pub fn report(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
        status: RunStatus,
    ) -> Result<ObservationId, Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        pane.with_process()?;
        if pane.badge.take().is_some() {
            self.badges.insert(session);
        }
        let id = match &mut pane.run {
            Some(run) if run.process == Some(process) => {
                run.status = status;
                run.id
            }
            Some(_) => return Err(Rejected::IdentityChanged),
            None => {
                let at = (self.clock)();
                state.last_observation += 1;
                let id = ObservationId(state.last_observation);
                let start_order = crate::agents::order_of(at, state.last_observation);
                pane.run = Some(Run {
                    id,
                    process: Some(process),
                    start_order,
                    status,
                    seen: 0,
                    state: None,
                    request: 0,
                    restored: None,
                    question: None,
                });
                state.runs.insert(id, session);
                id
            }
        };
        self.touched.insert(id);
        Ok(id)
    }

    /// Recognizes `cli` in the pane without a run: a product whose adapter
    /// is not verified shows a badge only, which grants nothing and starts
    /// no observation. `None` clears it. A badge equal to the pane's is no
    /// change.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`], and [`Rejected::HasRun`] when
    /// the pane has a run.
    pub fn recognize(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        cli: Option<CliId>,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        pane.with_process()?;
        if pane.run.is_some() {
            return Err(Rejected::HasRun);
        }
        pane.badge = cli;
        self.badges.insert(session);
        Ok(())
    }

    /// Applies an OSC 7501 report read from the pane's output to its run
    /// (#1049), through [`AgentState::apply`], so numbering, precedence and
    /// the `clear` release hold as for a managed launch. `stamp` numbers the
    /// pane's reports.
    ///
    /// The screen is read no more once the program reports itself, so what
    /// the rules said goes with the first report. A `clear` with no report to
    /// release is none: it changes nothing.
    ///
    /// Only a report of the root record that names the run's product in
    /// `app` counts, and the root record's release, which Codex sends with
    /// no `app` when it exits: it can only make the activity Unknown. The
    /// scanner never makes a report of a query. Besides it only screen rules
    /// ([`Self::screen_report`]) set an observed run's activity: a hook needs
    /// a launch key the run never has, and OSC 9, OSC 777, BEL, output volume,
    /// process presence and exit codes are not proven on observed runs. A report read before the run was found, under an
    /// older generation or for another process is rejected, so output of an
    /// earlier command never reaches a run. Returns whether the row changed.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`], [`Rejected::NoRun`] without a
    /// run and [`Rejected::Unbound`] for a child record or another app.
    pub fn status_report(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
        report: &StatusReport,
        stamp: Stamp,
    ) -> Result<bool, Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        let run = pane.run.as_mut().ok_or(Rejected::NoRun)?;
        if run.process != Some(process) {
            return Err(Rejected::IdentityChanged);
        }
        let release = report.state == StatusState::Clear && report.app.is_none();
        if report.id.is_some()
            || !(release || report.app.as_deref() == Some(run.status.cli.as_str()))
        {
            return Err(Rejected::Unbound);
        }
        let reported = run.state.and_then(|state| state.osc_report());
        if report.state == StatusState::Clear
            && reported.is_none_or(|last| last == StatusState::Clear)
        {
            return Ok(false);
        }
        let last = run.state.map_or_else(
            || AgentState::discovered(stamp.at),
            AgentState::forget_screen,
        );
        let next = last.apply(Evidence::Osc7501(stamp, report.state));
        Ok(settle(
            run,
            last,
            next,
            report.question.as_ref(),
            None,
            &mut self.touched,
        ))
    }

    /// Applies what the screen rules read of the pane's run (ADR 0051):
    /// activity, and Unconfirmed for a turn they saw end. Returns whether the
    /// row changed.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`], and [`Rejected::NoRun`] without
    /// a run.
    pub fn screen_report(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
        report: ScreenReport,
        stamp: Stamp,
        rule: Option<RuleRef>,
    ) -> Result<bool, Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        let run = pane.run.as_mut().ok_or(Rejected::NoRun)?;
        if run.process != Some(process) {
            return Err(Rejected::IdentityChanged);
        }
        let last = run
            .state
            .unwrap_or_else(|| AgentState::discovered(stamp.at));
        let next = last.apply(Evidence::Screen(stamp, report));
        Ok(settle(run, last, next, None, rule, &mut self.touched))
    }

    /// The screen of a run it showed asking now asks something else: a new
    /// request. Another source that holds the status told of its own already.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::status_report`].
    pub fn asks_again(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        let run = pane.run.as_mut().ok_or(Rejected::NoRun)?;
        if run.process != Some(process) {
            return Err(Rejected::IdentityChanged);
        }
        if run.status.activity.needs_input() && run.status.source == Some(Source::Screen) {
            run.request += 1;
            self.touched.insert(run.id);
        }
        Ok(())
    }

    /// What the run shows now came with the restore of its terminal from
    /// before this run of the app ([`Observation::restored`]).
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::status_report`].
    pub fn restored(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
    ) -> Result<(), Rejected> {
        self.mark_restored(session, generation, Some(process))
    }

    fn mark_restored(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: Option<ProcessIdentity>,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        let run = pane.run.as_mut().ok_or(Rejected::NoRun)?;
        if run.process != process {
            return Err(Rejected::IdentityChanged);
        }
        let shown = Some((run.request, run.status.result_serial));
        if run.restored != shown {
            run.restored = shown;
            self.touched.insert(run.id);
        }
        Ok(())
    }

    /// Takes a report of a pane claimed with
    /// [`ObservationHub::claim_reports`]. One whose `app` names a catalog
    /// product opens a run; the same product continues it, another replaces
    /// it under a new generation. A `clear` makes the run Unknown, even if
    /// a gap hid the replacement. `painted` marks a holder's picture: a run it
    /// opens starts with its result seen. Returns the pane's generation.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`], [`Rejected::Unbound`] for a
    /// child record or no catalog product and [`Rejected::NoRun`] for a
    /// `clear` of no run.
    pub fn followed_report(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        report: &StatusReport,
        stamp: Stamp,
        painted: bool,
    ) -> Result<RunGeneration, Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        pane.with_reports()?;
        if report.id.is_some() {
            return Err(Rejected::Unbound);
        }
        let clear = report.state == StatusState::Clear;
        let running = pane.run.as_ref().map(|run| run.status.cli.as_str());
        let same = running.is_some_and(|cli| match report.app.as_deref() {
            Some(app) => app == cli,
            None => clear,
        });
        let replaces = !same && running.is_some();
        let mut generation = generation;
        let opens = if same {
            None
        } else {
            let app = report.app.as_deref().and_then(AgentProduct::from_id);
            let cli = app.and_then(|product| CliId::new(product.id()));
            let cli = cli.ok_or(Rejected::Unbound)?;
            // The records reject stray clears and name the product even on a bare clear.
            let gap = pane
                .run
                .as_ref()
                .and_then(|run| run.state)
                .and_then(|state| state.stale_source());
            if clear && gap != Some(Source::Osc7501) {
                return Err(Rejected::NoRun);
            }
            Some(cli)
        };
        if replaces {
            generation = self.advance(session, generation)?;
        }
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        let opened = opens.is_some();
        if let Some(cli) = opens {
            let at = (self.clock)();
            state.last_observation += 1;
            let id = ObservationId(state.last_observation);
            let start_order = crate::agents::order_of(at, state.last_observation);
            pane.run = Some(Run {
                id,
                process: None,
                start_order,
                status: RunStatus::found(cli),
                seen: 0,
                state: None,
                request: 0,
                restored: None,
                question: None,
            });
            state.runs.insert(id, session);
        }
        let run = pane.run.as_mut().ok_or(Rejected::NoRun)?;
        let last = run
            .state
            .unwrap_or_else(|| AgentState::discovered(stamp.at));
        let next = last.apply(Evidence::Osc7501(stamp, report.state));
        settle(
            run,
            last,
            next,
            report.question.as_ref(),
            None,
            &mut self.touched,
        );
        if opened {
            if painted {
                run.seen = run.status.result_serial;
            }
            self.touched.insert(run.id);
        }
        Ok(generation)
    }

    /// As [`Batch::status_gap`], for a run known by its reports alone.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::followed_report`].
    pub fn followed_gap(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        pane.with_reports()?;
        let run = pane.run.as_mut().ok_or(Rejected::NoRun)?;
        run.state = run.state.map(|state| state.mark_gap(Source::Osc7501));
        Ok(())
    }

    /// The link of a report-only pane is back: its run, if any, is current
    /// again.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::followed_report`].
    pub fn reports_back(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        pane.with_reports()?;
        if let Some(run) = &mut pane.run {
            run.status.stale = false;
            self.touched.insert(run.id);
        }
        Ok(())
    }

    /// This device showed the result numbered `serial` of run `id`. Only the
    /// serial on show counts: an older or a later one changes nothing.
    /// Returns the run's session when the mark holds.
    pub fn seen(&mut self, id: ObservationId, serial: u64) -> Option<SessionId> {
        let session = *self.state.runs.get(&id)?;
        let run = self.state.panes.get_mut(&session)?.run.as_mut()?;
        if run.status.result_serial != serial {
            return None;
        }
        if run.seen != serial {
            run.seen = serial;
            self.touched.insert(id);
        }
        Some(session)
    }

    /// Changes of the run's OSC 7501 records were lost before the next one:
    /// a turn end after this counts as a new result.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::status_report`].
    pub fn status_gap(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        let run = pane.run.as_mut().ok_or(Rejected::NoRun)?;
        if run.process != Some(process) {
            return Err(Rejected::IdentityChanged);
        }
        run.state = run.state.map(|state| state.mark_gap(Source::Osc7501));
        Ok(())
    }

    /// Output of the run's screen was lost before its rules read it: a
    /// question may be in it until the screen is read again. The row stays.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`].
    pub fn screen_gap(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        if let Some(run) = &mut pane.run {
            run.state = run.state.map(|state| state.mark_gap(Source::Screen));
        }
        Ok(())
    }

    /// Marks the pane's run stale: a transient read failure, a failed exit
    /// registration or a disconnect. Not an exit. Without a run, nothing.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`].
    pub fn mark_stale(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        if let Some(run) = &mut pane.run {
            run.status.stale = true;
            self.touched.insert(run.id);
        }
        Ok(())
    }

    /// Marks the pane's run fresh again: a read verified `process` after a
    /// read failure, a failed exit registration or a reconnect. Changes only
    /// the stale flag, so what another producer reported since stays.
    /// Without a run, nothing.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`].
    pub fn mark_fresh(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
    ) -> Result<(), Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        match &mut pane.run {
            Some(run) if run.process == Some(process) => {
                run.status.stale = false;
                self.touched.insert(run.id);
                Ok(())
            }
            Some(_) => Err(Rejected::IdentityChanged),
            None => Ok(()),
        }
    }

    /// A signal issued under `generation` ends what the pane had: a reset,
    /// a run replacement, a verified prompt return. Removes its run and
    /// starts a new generation.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`].
    pub fn advance(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
    ) -> Result<RunGeneration, Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        if let Some(run) = pane.run.take() {
            state.runs.remove(&run.id);
            self.touched.insert(run.id);
        }
        if pane.badge.take().is_some() {
            self.badges.insert(session);
        }
        state.last_generation += 1;
        pane.generation = RunGeneration::new(state.last_generation);
        Ok(pane.generation)
    }

    /// A verified exit of `process`, from an exit wait or a read, issued
    /// under `generation`. Advances the pane when that process is its run,
    /// and when the pane has no run yet: the exit may be a candidate's still
    /// being confirmed, and a read issued before it must not bind it.
    ///
    /// # Errors
    /// [`Rejected`] as for [`Batch::report`].
    pub fn exited(
        &mut self,
        session: SessionId,
        generation: RunGeneration,
        process: ProcessIdentity,
    ) -> Result<RunGeneration, Rejected> {
        let state = &mut *self.state;
        let pane = current(&mut state.panes, &state.managed, session, generation)?;
        pane.with_process()?;
        match &pane.run {
            Some(run) if run.process == Some(process) => self.advance(session, generation),
            Some(_) => Err(Rejected::IdentityChanged),
            None => self.advance(session, generation),
        }
    }

    /// The pane's session was replaced by `to` (a reconnect) on the same
    /// host, while the old session is still claimed. Starts a new
    /// generation. Keeps the run, marked stale until the producer verifies
    /// it again, only when `to` reaches the same stable pane on the same
    /// connection or server instance: nothing else proves the new session
    /// reaches the same process tree, so otherwise the run is removed.
    ///
    /// The producer's [`RunTracker::rebind`](engine::RunTracker::rebind)
    /// belongs in the same batch, with no other call for `session` between
    /// the two: an exit handled in between would make the tracker forget a
    /// run this kept.
    ///
    /// # Errors
    /// [`Rejected::UnknownSession`], [`Rejected::Managed`],
    /// [`Rejected::SessionTaken`], [`Rejected::OtherHost`],
    /// [`Rejected::OtherKind`] or [`Rejected::Unobservable`]. The attach path
    /// then claims `to` instead.
    pub fn rebind(&mut self, session: SessionId, to: PaneAttach) -> Result<Rebound, Rejected> {
        let state = &mut *self.state;
        let PaneAttach {
            binding: to,
            root,
            managed,
        } = to;
        if managed || state.managed.contains(&session) || state.managed.contains(&to.session) {
            return Err(Rejected::Managed);
        }
        if to.session != session
            && (state.panes.contains_key(&to.session) || state.legacy.contains_key(&to.session))
        {
            return Err(Rejected::SessionTaken);
        }
        let from = state.panes.get(&session).ok_or(Rejected::UnknownSession)?;
        from.with_process()?;
        if from.binding.host != to.host {
            return Err(Rejected::OtherHost);
        }
        if root.is_none() {
            return Err(Rejected::Unobservable);
        }
        let Some(mut pane) = state.panes.remove(&session) else {
            return Err(Rejected::UnknownSession);
        };
        state.last_generation += 1;
        pane.generation = RunGeneration::new(state.last_generation);
        // A badge is a read of the old session; the producer reads the new one.
        if pane.badge.take().is_some() {
            self.badges.insert(session);
        }
        let same_pane = pane.binding.instance == to.instance
            && pane.binding.pane.is_some()
            && pane.binding.pane == to.pane;
        let kept = same_pane && pane.run.is_some();
        if !same_pane {
            if let Some(run) = pane.run.take() {
                state.runs.remove(&run.id);
                self.touched.insert(run.id);
            }
        } else if let Some(run) = &mut pane.run {
            run.status.stale = true;
            state.runs.insert(run.id, to.session);
            self.touched.insert(run.id);
        }
        let generation = pane.generation;
        pane.binding = to;
        state.panes.insert(pane.binding.session, pane);
        Ok(Rebound { generation, kept })
    }

    /// A claimed session now runs a managed agent: the managed path owns it
    /// from now on. Removes an observed run in this batch. A session with no
    /// claim (not attached yet, or ended) is ignored, so no mark outlives
    /// its session; one that is managed from its launch says so in
    /// [`PaneAttach::managed`]. With the switch off there is nothing to take
    /// over, and nothing is recorded.
    pub fn mark_managed(&mut self, session: SessionId) {
        if self.mode == ObserverMode::Legacy || self.state.recorded(session).is_none() {
            return;
        }
        self.drop_pane(session);
        self.state.legacy.remove(&session);
        self.state.managed.insert(session);
    }

    /// The session ended.
    pub fn end(&mut self, session: SessionId) {
        self.drop_pane(session);
        self.state.legacy.remove(&session);
        self.state.managed.remove(&session);
    }

    fn drop_pane(&mut self, session: SessionId) {
        let Some(pane) = self.state.panes.remove(&session) else {
            return;
        };
        if pane.badge.is_some() {
            self.badges.insert(session);
        }
        if let Some(run) = pane.run {
            self.state.runs.remove(&run.id);
            self.touched.insert(run.id);
        }
    }
}

impl Pane {
    /// For a change that only a pane with a probe root takes.
    fn with_process(&self) -> Result<(), Rejected> {
        if self.reports {
            return Err(Rejected::OtherKind);
        }
        Ok(())
    }

    /// For a change that only a report-only pane takes.
    fn with_reports(&self) -> Result<(), Rejected> {
        if self.reports {
            return Ok(());
        }
        Err(Rejected::OtherKind)
    }
}

/// The pane, when `generation` is its current one.
fn current<'a>(
    panes: &'a mut HashMap<SessionId, Pane>,
    managed: &HashSet<SessionId>,
    session: SessionId,
    generation: RunGeneration,
) -> Result<&'a mut Pane, Rejected> {
    if managed.contains(&session) {
        return Err(Rejected::Managed);
    }
    let pane = panes.get_mut(&session).ok_or(Rejected::UnknownSession)?;
    if pane.generation == generation {
        Ok(pane)
    } else {
        Err(Rejected::StaleGeneration)
    }
}

/// Takes what the run's status machine says after new evidence moved it from
/// `last` to `next`. Evidence that was taken is a new request when the run now
/// needs input and did not before, asks for another kind or asks `question`,
/// one not asked last. Returns whether the row changed or the run asked.
fn settle(
    run: &mut Run,
    last: AgentState,
    next: AgentState,
    question: Option<&AgentQuestion>,
    rule: Option<RuleRef>,
    touched: &mut BTreeSet<ObservationId>,
) -> bool {
    run.state = Some(next);
    let taken = next.confirmation_revision() != last.confirmation_revision();
    let new_question =
        question.filter(|&question| taken && run.question.as_ref() != Some(question));
    let asked = taken
        && next.activity().needs_input()
        && (new_question.is_some()
            || !run.status.activity.needs_input()
            || run.status.input_kind != next.input_kind());
    if let Some(question) = new_question {
        run.question = Some(question.clone());
    }
    if asked {
        run.request += 1;
    }
    let status = RunStatus {
        activity: next.activity(),
        input_kind: next.input_kind(),
        result: next.result(),
        result_serial: next.result_serial(),
        source: next.source(),
        rule: rule.filter(|_| next.source() == Some(Source::Screen)),
        ..run.status.clone()
    };
    if status == run.status && !asked {
        return false;
    }
    run.status = status;
    touched.insert(run.id);
    true
}

/// Numbers and sends the net change of each touched run and badge:
/// removals, then badges, then upserts. O((t + b) log n) for t touched runs,
/// b touched badges and n live runs.
fn publish(
    state: &mut HubState,
    touched: &BTreeSet<ObservationId>,
    badges: &BTreeSet<SessionId>,
    changes: &broadcast::Sender<ObservationChange>,
) {
    let mut removals = Vec::new();
    let mut upserts = Vec::new();
    for &id in touched {
        let live = state
            .runs
            .get(&id)
            .and_then(|session| state.panes.get(session))
            .and_then(|pane| {
                pane.run
                    .as_ref()
                    .filter(|run| run.id == id)
                    .map(|run| (pane, run))
            });
        let old = state.published.get(&id);
        match (live, old) {
            (Some((pane, run)), old) => {
                let unchanged = old.is_some_and(|old| {
                    old.session == pane.binding.session
                        && old.generation == pane.generation
                        && old.start_order == run.start_order
                        && old.status == run.status
                        && old.seen_serial == run.seen
                        && old.request == run.request
                        && old.restored == run.restored
                });
                if !unchanged {
                    upserts.push(Observation {
                        id,
                        session: pane.binding.session,
                        generation: pane.generation,
                        start_order: run.start_order.clone(),
                        status: run.status.clone(),
                        seen_serial: run.seen,
                        request: run.request,
                        restored: run.restored,
                        revision: old.map_or(1, |old| old.revision + 1),
                    });
                }
            }
            (None, Some(_)) => removals.push(id),
            (None, None) => {}
        }
    }
    let badge_changes: Vec<_> = badges
        .iter()
        .filter_map(|&session| {
            let live = state
                .panes
                .get(&session)
                .and_then(|pane| pane.badge.clone());
            (state.published_badges.get(&session) != live.as_ref())
                .then_some(ChangeKind::Badge { session, cli: live })
        })
        .collect();
    let kinds = removals
        .into_iter()
        .map(ChangeKind::Removed)
        .chain(badge_changes)
        .chain(upserts.into_iter().map(ChangeKind::Upsert));
    for kind in kinds {
        match &kind {
            ChangeKind::Removed(id) => {
                state.published.remove(id);
            }
            ChangeKind::Upsert(row) => {
                state.published.insert(row.id, row.clone());
            }
            ChangeKind::Badge { session, cli } => match cli {
                Some(cli) => {
                    state.published_badges.insert(*session, cli.clone());
                }
                None => {
                    state.published_badges.remove(session);
                }
            },
        }
        state.seq += 1;
        // No subscriber is not an error: a later one starts from a snapshot.
        let _ = changes.send(ObservationChange {
            seq: state.seq,
            kind,
        });
    }
}

/// What [`ObservationMirror::apply`] did with an item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Applied {
    Applied,
    /// At or below the watermark, or an older revision: already known.
    Ignored,
    /// Changes were lost or no snapshot is loaded: load a new snapshot.
    NeedsSnapshot,
}

/// The reference consumer: rows and badges rebuilt from a snapshot and the
/// stream, as the desktop store does (#1047).
#[derive(Debug, Default)]
pub struct ObservationMirror {
    watermark: Option<u64>,
    rows: BTreeMap<ObservationId, Observation>,
    badges: BTreeMap<SessionId, CliId>,
    /// The newest generation seen per session. Kept past a row's removal, so
    /// an upsert of a generation the pane has left never brings a run back.
    generations: HashMap<SessionId, RunGeneration>,
}

impl ObservationMirror {
    pub fn load(&mut self, snapshot: ObservationSnapshot) {
        self.generations = snapshot
            .rows
            .iter()
            .map(|row| (row.session, row.generation))
            .collect();
        self.rows = snapshot.rows.into_iter().map(|row| (row.id, row)).collect();
        self.badges = snapshot
            .badges
            .into_iter()
            .map(|badge| (badge.session, badge.cli))
            .collect();
        self.watermark = Some(snapshot.watermark);
    }

    /// Applies one stream item. O(log n).
    pub fn apply(&mut self, item: StreamItem) -> Applied {
        let Some(watermark) = self.watermark else {
            return Applied::NeedsSnapshot;
        };
        let change = match item {
            StreamItem::Gap => {
                self.watermark = None;
                return Applied::NeedsSnapshot;
            }
            StreamItem::Change(change) => change,
        };
        if change.seq <= watermark {
            return Applied::Ignored;
        }
        if change.seq != watermark + 1 {
            self.watermark = None;
            return Applied::NeedsSnapshot;
        }
        self.watermark = Some(change.seq);
        match change.kind {
            ChangeKind::Upsert(row) => {
                let older = self
                    .rows
                    .get(&row.id)
                    .is_some_and(|old| old.revision >= row.revision)
                    || self
                        .generations
                        .get(&row.session)
                        .is_some_and(|&seen| seen > row.generation);
                if older {
                    return Applied::Ignored;
                }
                self.generations.insert(row.session, row.generation);
                // A pane shows one run: a newer one replaces any other there.
                self.rows
                    .retain(|id, old| *id == row.id || old.session != row.session);
                self.rows.insert(row.id, row);
            }
            ChangeKind::Removed(id) => {
                self.rows.remove(&id);
            }
            ChangeKind::Badge { session, cli } => match cli {
                Some(cli) => {
                    self.badges.insert(session, cli);
                }
                None => {
                    self.badges.remove(&session);
                }
            },
        }
        Applied::Applied
    }

    /// The number of the last change applied; `None` until a snapshot loads.
    pub const fn watermark(&self) -> Option<u64> {
        self.watermark
    }

    /// Ordered by observation id.
    pub fn rows(&self) -> impl Iterator<Item = &Observation> {
        self.rows.values()
    }

    /// The badge each pane shows, ordered by session.
    pub fn badges(&self) -> impl Iterator<Item = (SessionId, &CliId)> {
        self.badges.iter().map(|(&session, cli)| (session, cli))
    }
}

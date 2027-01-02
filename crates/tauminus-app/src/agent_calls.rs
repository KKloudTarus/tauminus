// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Which agent opened which, and what their commands do (#1187).
//!
//! [`AgentCalls`] keeps one [`AgentNode`] per agent launched with calls on. A
//! plain terminal has none: its session id is the parent of what it opens.
//!
//! # Who may do what
//!
//! Every caller in a running local terminal sees and controls every node:
//! "You can wait for, read from, send to or stop other agents" (the guide).
//! A caller whose session does not run is refused, and a plain terminal is no
//! target: it has nothing to read and cannot receive.
//!
//! # One lock
//!
//! The nodes and the waits are under one lock, never held across an await or
//! a call to an adapter or the launcher. A state is checked and a wait
//! registered under the same hold, and so are the limits and an insert.
//! `AgentAdapter::hook` is the one call made under it: taking the held
//! messages and the change of the turn are one step.
//!
//! # One owner of the held messages
//!
//! They stay with the worker until its CLI has them. Whoever has the worker's
//! `order` lock may hand them over: a delivery, which goes on without the
//! client that asked for it, or the hook that ends a turn. A worker that is
//! closing gets none, and its end counts them.
//!
//! # One report
//!
//! Each stop and end reaches a running opener once: by its own `wait` when
//! that takes the result, else as one message.
//!
//! Tasks, messages, answers and screens stay in memory. The store gets ids
//! and the CLI's conversation reference, and the log neither.

pub mod intro;
pub mod limits;
#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tauminus_domain::agent_call::{
    AgentEvent, AgentNode, CallState, Change, IdError, LIMITS_FILE, Limits, Reason, SHORT_ID,
    StopReport, TreeLimit, elapsed_text, find_id, marked, shown_id,
};
use tauminus_domain::agent_call_wire::MAX_LINE;
use tauminus_domain::agent_launch::{AgentCli, LaunchToken, validate_arg_list};
use tauminus_domain::{HostPath, HostRef, OsFamily, SessionId};
use thiserror::Error;
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;
use tracing::warn;

use crate::ports::{
    AgentAdapter, AgentEvents, CallTerminals, CallerTerminal, Delivery, EntryKind, FsError, Hook,
    HookReply, HostFs, LaunchCtx, ProjectFs, ProjectReadHandle, WorkerCli, WorkerLauncher,
    WorkerSlot,
};
use crate::state::{AgentLinkRecord, StateError, StateStore};

/// How long one `wait` call lasts.
pub const WAIT_LIMIT: Duration = Duration::from_secs(50);

/// The most of a limits file that is read.
const MAX_LIMITS_BYTES: u64 = 64 * 1024;

/// What a hook's reply line has beside its `stdout` as a JSON string:
/// `{"stdout":,"v":1}` and the LF.
const REPLY_FIELDS: usize = 18;

/// The room left for what an adapter prints around the held messages.
const ADAPTER_ROOM: usize = 4 * 1024;

/// The most messages a busy worker holds for the end of its turn: as many as
/// a terminal's input queue (`tauminus-pty`) takes.
const HELD_MESSAGES: usize = 64;

/// Reported when a headless worker has no conversation reference to resume.
const NO_CONVERSATION: &str = "This CLI cannot go on with its conversation.";

/// The checkout a start asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Worktree {
    Unnamed,
    Named(String),
}

#[derive(Clone)]
pub struct StartRequest {
    /// The command name, as `claude` or `codex`.
    pub cli: String,
    pub headless: bool,
    /// The caller's working directory.
    pub folder: String,
    pub task: String,
    pub args: Vec<String>,
    pub worktree: Option<Worktree>,
}

impl std::fmt::Debug for StartRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartRequest")
            .field("headless", &self.headless)
            .finish_non_exhaustive()
    }
}

/// One row of `ls`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Listed {
    pub id: String,
    pub cli: &'static str,
    pub state: CallState,
    pub elapsed: Option<String>,
    pub parent: Option<String>,
}

/// A stop, as a `wait` reply carries it.
#[derive(Clone, PartialEq, Eq)]
pub struct Reported {
    pub reason: &'static str,
    /// The part of the answer to show.
    pub answer: Option<String>,
    pub detail: Option<String>,
    pub path: Option<String>,
    pub branch: Option<String>,
    /// Held messages that the end dropped.
    pub dropped: usize,
}

impl std::fmt::Debug for Reported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Reported")
            .field("reason", &self.reason)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub id: String,
    pub state: CallState,
    pub elapsed: Option<String>,
    /// The last stop, for an idle or ended agent.
    pub report: Option<Reported>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Waited {
    NoneRunning,
    /// With the agent's status when the wait named one.
    StillRunning(Option<Status>),
    Changed(Status),
}

#[derive(Clone, PartialEq, Eq)]
pub enum Read {
    Answer(String),
    Screen {
        state: CallState,
        elapsed: Option<String>,
        screen: String,
    },
}

impl std::fmt::Debug for Read {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Answer(_) => f.write_str("Answer"),
            Self::Screen { state, .. } => write!(f, "Screen({state:?})"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    Delivered,
    /// Until the turn in progress ends.
    Held,
}

/// Why a command was refused.
#[derive(Clone, PartialEq, Eq, Error)]
pub enum CallError {
    #[error("This terminal has no running session.")]
    NotInSession,
    #[error("No agent has this ID.")]
    NotFound,
    #[error("More than one agent has this ID. Use all 32 digits.")]
    Ambiguous,
    #[error("{0}")]
    CliUnavailable(String),
    #[error("{0}")]
    Config(String),
    #[error("{0}")]
    Limit(TreeLimit),
    #[error("This agent has no answer yet.")]
    NoAnswer,
    #[error("{0}")]
    CannotReceive(String),
    #[error("This message is too long to hold until the turn ends.")]
    TooLarge,
    #[error(
        "This agent already holds {HELD_MESSAGES} messages or 1 MiB until its turn ends. Send again once it stops."
    )]
    HeldFull,
    #[error("This agent is not running.")]
    NotRunning,
    #[error("{0}")]
    Invalid(String),
    #[error("{0}")]
    Failed(String),
}

impl CallError {
    /// The wire code.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            Self::NotInSession => "not_in_session",
            Self::NotFound => "not_found",
            Self::Ambiguous => "ambiguous",
            Self::CliUnavailable(_) => "cli_unavailable",
            Self::Config(_) => "config",
            Self::Limit(TreeLimit::Depth { .. }) => "depth",
            Self::Limit(TreeLimit::Children { .. }) => "children",
            Self::NoAnswer => "no_answer",
            Self::CannotReceive(_) => "cannot_receive",
            Self::TooLarge | Self::HeldFull => "too_large",
            Self::NotRunning => "not_running",
            Self::Invalid(_) => "invalid",
            Self::Failed(_) => "failed",
        }
    }
}

/// The code only: a cause can quote content.
impl std::fmt::Debug for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl From<IdError> for CallError {
    fn from(error: IdError) -> Self {
        match error {
            IdError::NotFound => Self::NotFound,
            IdError::Ambiguous => Self::Ambiguous,
        }
    }
}

/// A New agent launch with calls on: a root.
#[derive(Debug, Clone)]
pub struct NewAgent {
    pub session: SessionId,
    pub token: LaunchToken,
    pub cli: AgentCli,
    pub host: HostRef,
    pub folder: Option<String>,
}

/// What a New agent launch takes from [`AgentCalls::register`].
pub struct Registered {
    pub adapter: Arc<dyn AgentAdapter>,
    pub intro: String,
}

impl std::fmt::Debug for Registered {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Registered").finish_non_exhaustive()
    }
}

/// The tree of agent calls. A clone is the same tree.
#[derive(Clone)]
pub struct AgentCalls {
    shared: Arc<Shared>,
}

impl std::fmt::Debug for AgentCalls {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentCalls").finish_non_exhaustive()
    }
}

struct Shared {
    launcher: Arc<dyn WorkerLauncher>,
    terminals: Arc<dyn CallTerminals>,
    files: Arc<dyn HostFs>,
    /// Link writes, made in this order by one task.
    links: mpsc::UnboundedSender<(LinkWrite, oneshot::Sender<Result<(), StateError>>)>,
    /// Epoch milliseconds, and the instant they were read at.
    epoch: (u64, Instant),
    book: Mutex<Book>,
}

#[derive(Default)]
struct Book {
    agents: HashMap<SessionId, Entry>,
    waits: HashMap<u64, Waiting>,
    /// Running plain terminals whose ID went out with a message.
    senders: HashSet<SessionId>,
    /// Numbers nodes and waits in order.
    next: u64,
}

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent facts about one node, not one state"
)]
struct Entry {
    node: AgentNode,
    seq: u64,
    depth: u32,
    /// The root agent's launch folder, where the limits file is.
    root: Option<String>,
    adapter: Arc<dyn AgentAdapter>,
    intro: String,
    /// Keeps the messages to this agent in order. Who has it may hand over
    /// the held ones.
    order: Arc<tokio::sync::Mutex<()>>,
    /// Its terminal has opened and its process runs.
    open: bool,
    /// The process of the latest run has exited.
    exited: bool,
    /// A later run of a headless worker is starting.
    resuming: bool,
    /// While present, the first held text belongs to this run alone.
    task: Option<oneshot::Sender<Result<Sent, CallError>>>,
    /// The CLI reported its conversation.
    started: bool,
    /// Why the app is closing the terminal.
    closing: Option<Reason>,
    /// What the hooks of a headless run said: its exit ends the turn.
    hook_result: Option<(Reason, Option<String>)>,
    /// Stops and ends so far.
    turns: u64,
    /// Hooks that ended a turn: each one took what was held.
    stop_hooks: u64,
    /// A named turn may stop outside the hook before its hook arrives.
    active_turn: Option<String>,
    /// The turns of this run that ended, as the adapter names them. Any
    /// of them may be heard of again, so none is dropped before the run is.
    ended_turns: HashSet<String>,
    /// Recent turns started by a stream, which has no stop hook to collect held messages.
    stream_turns: VecDeque<String>,
    linked: bool,
    /// Its result is still wanted: listed and readable.
    kept: bool,
}

impl Entry {
    fn new(node: AgentNode, adapter: Arc<dyn AgentAdapter>, intro: String) -> Self {
        Self {
            node,
            seq: 0,
            depth: 0,
            root: None,
            adapter,
            intro,
            order: Arc::default(),
            open: false,
            exited: false,
            resuming: false,
            task: None,
            started: false,
            closing: None,
            hook_result: None,
            turns: 0,
            stop_hooks: 0,
            active_turn: None,
            ended_turns: HashSet::new(),
            stream_turns: VecDeque::new(),
            linked: true,
            kept: true,
        }
    }

    fn ended(&self) -> bool {
        self.node.state == CallState::Ended
    }

    /// Ended, or about to: it takes no more work.
    fn over(&self) -> bool {
        self.ended() || self.closing.is_some()
    }

    fn running(&self) -> bool {
        self.open && !self.exited && !self.over()
    }

    fn discard_task(&mut self) {
        if self.task.take().is_some() {
            self.node.held.remove(0);
        }
    }

    fn finish_turn(&mut self) {
        if let Some(turn) = self.active_turn.take()
            && self.stream_turns.back() != Some(&turn)
        {
            self.ended_turns.insert(turn);
        }
    }

    fn link(&self) -> AgentLinkRecord {
        AgentLinkRecord {
            session: self.node.session.hex(),
            parent: self.node.parent.map(SessionId::hex),
            conversation: self.node.conversation.clone(),
        }
    }
}

struct Waiting {
    caller: SessionId,
    watch: HashSet<LaunchToken>,
    done: oneshot::Sender<Woken>,
}

struct Woken {
    status: Status,
    /// Set for a wait of the opener.
    debt: Option<Arc<Debt>>,
}

/// A report owed to an opener. It goes as a message when its last holder
/// drops it unpaid, so a wait that never read it does not lose it.
struct Debt {
    calls: AgentCalls,
    opener: LaunchToken,
    text: String,
    paid: AtomicBool,
}

impl Drop for Debt {
    fn drop(&mut self) {
        if self.paid.load(Ordering::Acquire) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let calls = self.calls.clone();
        let opener = self.opener.clone();
        let text = std::mem::take(&mut self.text);
        runtime.spawn(async move {
            if let Err(error) = calls.post(&opener, text).await {
                warn!(
                    code = error.code(),
                    "an agent's result did not reach its opener"
                );
            }
        });
    }
}

/// Unregisters a wait however it ends.
struct Registration<'a> {
    calls: &'a AgentCalls,
    key: u64,
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.calls.lock().waits.remove(&self.key);
    }
}

/// One run of a worker.
struct Run {
    cli: AgentCli,
    host: HostRef,
    folder: String,
    args: Vec<String>,
    intro: String,
    task: String,
    resume: Option<String>,
    headless: bool,
    adapter: Arc<dyn AgentAdapter>,
    /// The write of the link the run needs.
    link: Saved,
}

/// Held messages, and the worker whose next run takes them.
type HeldFor = (LaunchToken, Vec<String>);

/// The result of a task sent separately from the launch arguments.
type Receipt = oneshot::Receiver<Result<Sent, CallError>>;

/// How a link write ended.
type Saved = oneshot::Receiver<Result<(), StateError>>;

async fn link_saved(link: Saved) -> Result<(), String> {
    match link.await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(error)) => Err(format!("this agent could not be recorded: {error}")),
        Err(_) => Err("this agent could not be recorded".into()),
    }
}

/// Why a run did not start.
enum Unopened {
    /// The adapter could not build it, as when the CLI cannot resume.
    Adapter(String),
    Terminal(String),
}

impl Unopened {
    fn cause(self) -> String {
        match self {
            Self::Adapter(cause) | Self::Terminal(cause) => cause,
        }
    }
}

enum LinkWrite {
    Put(AgentLinkRecord),
    Move(String, String),
    Delete(String),
    #[cfg(test)]
    Flush,
}

async fn write_links(
    store: Arc<dyn StateStore>,
    mut writes: mpsc::UnboundedReceiver<(LinkWrite, oneshot::Sender<Result<(), StateError>>)>,
) {
    while let Some((write, saved)) = writes.recv().await {
        let done = match write {
            LinkWrite::Put(link) => store.put_agent_link(link).await,
            LinkWrite::Move(from, to) => store.move_agent_link(from, to).await,
            LinkWrite::Delete(session) => store.delete_agent_link(session).await.map(drop),
            #[cfg(test)]
            LinkWrite::Flush => Ok(()),
        };
        if let Err(error) = &done {
            warn!(%error, "an agent link could not be saved");
        }
        let _ = saved.send(done);
    }
}

impl Book {
    fn find(&self, token: &LaunchToken) -> Option<&Entry> {
        self.agents
            .values()
            .find(|entry| entry.node.token == *token)
    }

    fn find_mut(&mut self, token: &LaunchToken) -> Option<&mut Entry> {
        self.agents
            .values_mut()
            .find(|entry| entry.node.token == *token)
    }

    /// The plain terminals that opened something.
    fn shells(&self) -> BTreeSet<SessionId> {
        let parents = self.agents.values().filter_map(|entry| entry.node.parent);
        parents
            .filter(|parent| !self.agents.contains_key(parent))
            .collect()
    }

    /// Every id `caller` can see: kept agents (with their tokens) and plain
    /// terminals that opened one or sent a message, plus `caller` itself when
    /// it is a plain terminal.
    fn visible_ids(&self, caller: Option<SessionId>) -> Vec<(String, Option<LaunchToken>)> {
        let mut shells = self.shells();
        shells.extend(&self.senders);
        if let Some(caller) = caller
            && !self.agents.contains_key(&caller)
        {
            shells.insert(caller);
        }
        let agents = self
            .agents
            .values()
            .filter(|entry| entry.kept)
            .map(|entry| {
                (
                    entry.node.token.as_str().to_owned(),
                    Some(entry.node.token.clone()),
                )
            });
        let shells = shells.into_iter().map(|session| (session.hex(), None));
        agents.chain(shells).collect()
    }

    /// `full` as `caller` sees it printed among the ids in use.
    fn shown(&self, full: &str, caller: Option<SessionId>) -> String {
        let visible = self.visible_ids(caller);
        shown_id(full, visible.iter().map(|(id, _)| id.as_str())).to_owned()
    }

    /// The printed id of what runs in `session`, as `caller` sees it.
    fn name(&self, session: SessionId, caller: Option<SessionId>) -> String {
        match self.agents.get(&session) {
            Some(entry) => self.shown(entry.node.token.as_str(), caller),
            None => self.shown(&session.hex(), caller),
        }
    }

    /// What `query` names: an agent, or `None` for a plain terminal.
    fn target(&self, query: &str, caller: SessionId) -> Result<Option<LaunchToken>, CallError> {
        let visible = self.visible_ids(Some(caller));
        let ids = visible
            .iter()
            .map(|(id, token)| (id.as_str(), token.clone()));
        Ok(find_id(query, ids)?)
    }

    fn agent(&self, query: &str, caller: SessionId) -> Result<&Entry, CallError> {
        let token = self.target(query, caller)?.ok_or(CallError::NotFound)?;
        self.find(&token).ok_or(CallError::NotFound)
    }

    fn status(&self, entry: &Entry, now: u64, caller: Option<SessionId>) -> Status {
        let id = self.shown(entry.node.token.as_str(), caller);
        let settled = matches!(entry.node.state, CallState::Idle | CallState::Ended);
        let report = entry.node.last_stop.as_ref().filter(|_| settled);
        Status {
            report: report.map(|report| reported(report, &id)),
            id,
            state: entry.node.state,
            elapsed: entry.node.elapsed_ms(now).map(elapsed_text),
        }
    }

    fn insert(&mut self, mut entry: Entry) {
        self.next += 1;
        entry.seq = self.next;
        self.agents.insert(entry.node.session, entry);
    }
}

fn reported(report: &StopReport, id: &str) -> Reported {
    Reported {
        reason: report.reason.label(),
        answer: report.shown_answer(id),
        detail: report.detail.clone(),
        path: report.path.clone(),
        branch: report.branch.clone(),
        dropped: report.dropped,
    }
}

impl AgentCalls {
    /// Must be called inside a tokio runtime, as every method that opens,
    /// delivers or reports.
    #[must_use]
    pub fn new(
        launcher: Arc<dyn WorkerLauncher>,
        terminals: Arc<dyn CallTerminals>,
        files: Arc<dyn HostFs>,
        store: Arc<dyn StateStore>,
    ) -> Self {
        let (links, writes) = mpsc::unbounded_channel();
        tokio::spawn(write_links(store, writes));
        let epoch = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |since| {
                u64::try_from(since.as_millis()).unwrap_or(u64::MAX)
            });
        Self {
            shared: Arc::new(Shared {
                launcher,
                terminals,
                files,
                links,
                epoch: (epoch, Instant::now()),
                book: Mutex::default(),
            }),
        }
    }

    // The commands.

    /// Every agent with a result still held, in the order they opened.
    ///
    /// # Errors
    /// The caller's session does not run.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "every command is async for its caller"
    )]
    pub async fn ls(&self, caller: SessionId) -> Result<Vec<Listed>, CallError> {
        self.caller(caller)?;
        let now = self.now();
        let book = self.lock();
        let visible = book.visible_ids(Some(caller));
        let mut prefixes = HashMap::new();
        for (id, _) in &visible {
            let full = id.as_str();
            let unique = prefixes.entry(&full[..SHORT_ID]).or_insert(Some(full));
            if *unique != Some(full) {
                *unique = None;
            }
        }
        let shown = |full: &str| {
            let short = &full[..SHORT_ID];
            match prefixes.get(short) {
                None => short,
                Some(Some(id)) if *id == full => short,
                _ => full,
            }
            .to_owned()
        };
        let mut entries: Vec<&Entry> = book.agents.values().filter(|entry| entry.kept).collect();
        entries.sort_unstable_by_key(|entry| entry.seq);
        Ok(entries
            .into_iter()
            .map(|entry| Listed {
                id: shown(entry.node.token.as_str()),
                cli: entry.node.cli.command().unwrap_or(entry.node.cli.id()),
                state: entry.node.state,
                elapsed: entry.node.elapsed_ms(now).map(elapsed_text),
                parent: entry
                    .node
                    .parent
                    .map(|parent| match book.agents.get(&parent) {
                        Some(agent) => shown(agent.node.token.as_str()),
                        None => shown(&parent.hex()),
                    }),
            })
            .collect())
    }

    /// Checks the request and the limits, then opens the worker behind the
    /// returned id. A later failure ends that agent with its cause.
    ///
    /// # Errors
    /// The request cannot be met; nothing was opened.
    pub async fn start(
        &self,
        caller: SessionId,
        request: StartRequest,
    ) -> Result<String, CallError> {
        let terminal = self.caller(caller)?;
        if request.worktree.is_some() {
            return Err(CallError::Failed(
                "This version cannot open a worktree yet.".into(),
            ));
        }
        validate_arg_list(&request.args).map_err(|e| CallError::Invalid(e.to_string()))?;
        let unavailable = || {
            let mode = if request.headless { "headless " } else { "" };
            CallError::CliUnavailable(format!(
                "`{}` cannot be opened as a {mode}worker here.",
                request.cli
            ))
        };
        let cli = AgentCli::ALL
            .into_iter()
            .find(|cli| cli.command() == Some(request.cli.as_str()))
            .ok_or_else(unavailable)?;
        // The limits are the root's: its host and launch folder.
        let (host, root, caller_was_agent) = match self.lock().agents.get(&caller) {
            Some(entry) => (entry.node.host.clone(), entry.root.clone(), true),
            None => (terminal.host, terminal.folder, false),
        };
        let clis = self.worker_clis(&host).await?;
        let offered = clis.iter().any(|worker| {
            worker.cli == cli
                && if request.headless {
                    worker.headless
                } else {
                    worker.tui
                }
        });
        if !offered {
            return Err(unavailable());
        }
        let limits = self.limits(&host, root.as_deref()).await?;
        let slot = self
            .shared
            .launcher
            .reserve(None)
            .map_err(CallError::Failed)?;
        let token = slot.token();
        let session = slot.session();
        let adapter = self.adapter(cli, session)?;
        let intro = intro::intro(&clis);
        let (id, run) = {
            let mut book = self.lock();
            self.caller(caller)?;
            let depth = match (caller_was_agent, book.agents.get(&caller)) {
                (_, Some(entry)) if !entry.ended() => entry.depth,
                (_, Some(_)) | (true, None) => return Err(CallError::NotInSession),
                (false, None) => 0,
            };
            let running = book
                .agents
                .values()
                .filter(|entry| entry.node.parent == Some(caller) && !entry.ended())
                .count();
            limits.admit(depth, running).map_err(CallError::Limit)?;
            let mut node = AgentNode::new(
                session,
                Some(caller),
                token.clone(),
                cli,
                host.clone(),
                Some(request.folder.clone()),
                request.headless,
            );
            node.accept_task(&request.task, self.now());
            let mut entry = Entry::new(node, Arc::clone(&adapter), intro.clone());
            entry.depth = depth + 1;
            entry.root = root;
            let mut run = Run {
                cli,
                host,
                folder: request.folder,
                args: request.args,
                intro,
                task: String::new(),
                resume: None,
                headless: request.headless,
                adapter,
                link: self.write(LinkWrite::Put(entry.link())),
            };
            book.insert(entry);
            // Only now is the new ID among those the sender's must differ from.
            run.task = marked(&book.name(caller, Some(caller)), &request.task);
            (book.shown(token.as_str(), Some(caller)), run)
        };
        let calls = self.clone();
        tokio::spawn(async move {
            if let Err(unopened) = calls.open(slot, run).await {
                calls.fail_start(session, unopened.cause());
            }
        });
        Ok(id)
    }

    /// Returns once the agent `id`, or one of the caller's busy workers,
    /// stops, asks or ends, at the latest after [`WAIT_LIMIT`].
    ///
    /// # Errors
    /// The caller's session does not run, or `id` names no agent.
    pub async fn wait(&self, caller: SessionId, id: Option<&str>) -> Result<Waited, CallError> {
        self.caller(caller)?;
        let (registration, done, named) = {
            let mut book = self.lock();
            let (watch, named) = if let Some(id) = id {
                let entry = book.agent(id, caller)?;
                if !entry.node.state.is_busy() {
                    return Ok(Waited::Changed(book.status(
                        entry,
                        self.now(),
                        Some(caller),
                    )));
                }
                let token = entry.node.token.clone();
                (HashSet::from([token.clone()]), Some(token))
            } else {
                let watch: HashSet<LaunchToken> = book
                    .agents
                    .values()
                    .filter(|entry| entry.node.parent == Some(caller) && entry.node.state.is_busy())
                    .map(|entry| entry.node.token.clone())
                    .collect();
                if watch.is_empty() {
                    return Ok(Waited::NoneRunning);
                }
                (watch, None)
            };
            let (send, done) = oneshot::channel();
            book.next += 1;
            let key = book.next;
            book.waits.insert(
                key,
                Waiting {
                    caller,
                    watch,
                    done: send,
                },
            );
            (Registration { calls: self, key }, done, named)
        };
        let woken = tokio::time::timeout(WAIT_LIMIT, done).await;
        drop(registration);
        if let Ok(Ok(woken)) = woken {
            if let Some(debt) = &woken.debt {
                debt.paid.store(true, Ordering::Release);
            }
            return Ok(Waited::Changed(woken.status));
        }
        let now = self.now();
        let book = self.lock();
        let entry = named.and_then(|token| book.find(&token));
        Ok(Waited::StillRunning(
            entry.map(|entry| book.status(entry, now, Some(caller))),
        ))
    }

    /// The latest answer of an idle or ended agent, else its screen.
    ///
    /// # Errors
    /// No such agent, no answer, or a screen that cannot be read.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "every command is async for its caller"
    )]
    pub async fn read(&self, caller: SessionId, id: &str) -> Result<Read, CallError> {
        self.caller(caller)?;
        let (session, state, elapsed, open) = {
            let book = self.lock();
            let entry = book.agent(id, caller)?;
            if matches!(entry.node.state, CallState::Idle | CallState::Ended) {
                let answer = entry.node.answer.clone();
                return answer.map(Read::Answer).ok_or(CallError::NoAnswer);
            }
            let elapsed = entry.node.elapsed_ms(self.now()).map(elapsed_text);
            (entry.node.session, entry.node.state, elapsed, entry.open)
        };
        let asking = state == CallState::Asking;
        let screen = match self.shared.terminals.screen_text(session, asking) {
            Ok(screen) => screen,
            // There is no terminal yet.
            Err(_) if !open => String::new(),
            Err(cause) => return Err(CallError::Failed(cause)),
        };
        Ok(Read::Screen {
            state,
            elapsed,
            screen,
        })
    }

    /// Sends a message under the caller's sender line.
    ///
    /// # Errors
    /// The target cannot take it; its state is unchanged.
    pub async fn send(&self, caller: SessionId, id: &str, text: &str) -> Result<Sent, CallError> {
        self.caller(caller)?;
        let (token, text) = {
            let mut book = self.lock();
            // Under the lock, so that an ended terminal is never kept.
            self.caller(caller)?;
            let token = book.target(id, caller)?.ok_or_else(|| {
                CallError::CannotReceive("A plain terminal cannot receive messages.".into())
            })?;
            // The message carries the sender's ID, which a reply names.
            if !book.agents.contains_key(&caller) {
                book.senders.insert(caller);
            }
            (token, marked(&book.name(caller, Some(caller)), text))
        };
        self.post(&token, text).await
    }

    /// Asks the agent's terminal to close. Its end is reported once it is
    /// confirmed.
    ///
    /// # Errors
    /// The agent has ended or its terminal has yet to open.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "every command is async for its caller"
    )]
    pub async fn stop(&self, caller: SessionId, id: &str) -> Result<(), CallError> {
        self.caller(caller)?;
        let (session, debt) = {
            let mut book = self.lock();
            let entry = book.agent(id, caller)?;
            if entry.over() {
                return Err(CallError::NotRunning);
            }
            let session = entry.node.session;
            if between_runs(entry) {
                let ended = AgentEvent::Ended(Reason::Stopped);
                (None, self.apply(&mut book, session, ended))
            } else if entry.open {
                if let Some(entry) = book.agents.get_mut(&session) {
                    entry.closing = Some(Reason::Stopped);
                }
                (Some(session), None)
            } else {
                return Err(CallError::NotRunning);
            }
        };
        drop(debt);
        match session {
            Some(session) if !self.shared.terminals.close(session) => {
                if let Some(entry) = self.lock().agents.get_mut(&session) {
                    entry.closing = None;
                }
                Err(CallError::NotRunning)
            }
            _ => Ok(()),
        }
    }

    /// One `tauminus hook` of a session's CLI. A session that was not
    /// launched with that CLI's adapter is ignored.
    #[expect(
        clippy::unused_async,
        clippy::unused_async_trait_impl,
        reason = "every command is async for its caller"
    )]
    pub async fn hook(&self, session: SessionId, cli: &str, hook: &Hook) -> HookReply {
        let (reply, debt) = {
            // One hold: a message is queued before this takes the queue, or
            // its sender sees that the hook has run.
            let mut book = self.lock();
            let Some(entry) = book.agents.get_mut(&session).filter(|entry| {
                entry.node.cli.command() == Some(cli) && !entry.ended() && !entry.exited
            }) else {
                return HookReply::default();
            };
            // Taken when no delivery is under way: that one hands over the
            // queue itself, and sees that the hook has run.
            let order = Arc::clone(&entry.order);
            let queue = order.try_lock();
            // A headless worker takes its held messages in its next run.
            let held: &[String] = if entry.node.headless
                || !entry.running()
                || entry.task.is_some()
                || queue.is_err()
            {
                &[]
            } else {
                &entry.node.held
            };
            let Ok((reply, taken)) = fitted_reply(entry.adapter.as_ref(), hook, &entry.intro, held)
            else {
                warn!(cli, "a hook could not be read");
                return HookReply::default();
            };
            let Some(event) = reply.event.clone() else {
                return reply;
            };
            let stops = matches!(event, AgentEvent::Stopped(..));
            let activity = matches!(event, AgentEvent::Working | AgentEvent::Asking);
            let mut unseen = false;
            if let Some(turn) = &reply.turn {
                // A late or repeated hook must not touch the turn that came after.
                if entry.ended_turns.contains(turn) {
                    return HookReply::default();
                }
                let current = entry.active_turn.as_ref() == Some(turn);
                if stops {
                    entry.ended_turns.insert(turn.clone());
                    // Its start is late, or was lost. Esc with no turn to end
                    // is no stop.
                    unseen = !current
                        && entry.node.state == CallState::Idle
                        && !entry.node.headless
                        && entry.closing.is_none()
                        && !matches!(event, AgentEvent::Stopped(Reason::Esc, _));
                } else if activity && current && entry.node.state == CallState::Idle {
                    return HookReply::default();
                }
            }
            if stops {
                entry.finish_turn();
                entry.stop_hooks += 1;
            }
            // A stop whose output carries held messages delivered them.
            let delivered = stops && !reply.stdout.is_empty() && taken > 0;
            if delivered {
                entry.node.held.drain(..taken);
            }
            if unseen {
                drop(self.apply(&mut book, session, AgentEvent::Working));
            }
            let debt = self.observe(&mut book, session, event);
            if activity
                && let Some(turn) = &reply.turn
                && let Some(entry) = book.agents.get_mut(&session)
                && entry.active_turn.as_ref() != Some(turn)
            {
                entry.finish_turn();
                entry.active_turn = Some(turn.clone());
            }
            if delivered {
                drop(self.apply(&mut book, session, AgentEvent::Working));
            }
            (reply, debt)
        };
        drop(debt);
        reply
    }
    // What the app tells the tree.

    /// Records a New agent launch with calls on, before it spawns.
    ///
    /// # Errors
    /// The CLI has no adapter, or the launch could not be recorded.
    pub async fn register(&self, agent: NewAgent) -> Result<Registered, CallError> {
        let clis = self.worker_clis(&agent.host).await?;
        let intro = intro::intro(&clis);
        let adapter = self.adapter(agent.cli, agent.session)?;
        let node = AgentNode::new(
            agent.session,
            None,
            agent.token,
            agent.cli,
            agent.host,
            agent.folder.clone(),
            false,
        );
        let mut entry = Entry::new(node, Arc::clone(&adapter), intro.clone());
        entry.root = agent.folder;
        entry.open = true;
        let link = self.write(LinkWrite::Put(entry.link()));
        link_saved(link).await.map_err(CallError::Failed)?;
        self.lock().insert(entry);
        Ok(Registered { adapter, intro })
    }

    /// The launch [`register`](Self::register) recorded did not start: the
    /// waits for it hear so, and it goes.
    pub fn unregister(&self, session: SessionId) {
        let debt = {
            let mut book = self.lock();
            let failed = Reason::Error("The agent did not start.".into());
            let debt = self.apply(&mut book, session, AgentEvent::Ended(failed));
            // The end drops it, unless something still refers to it.
            if book.agents.remove(&session).is_some() {
                drop(self.write(LinkWrite::Delete(session.hex())));
            }
            debt
        };
        drop(debt);
    }

    /// What a session's CLI said outside a hook, as OSC 7501 does.
    pub fn report(&self, session: SessionId, event: AgentEvent) {
        self.report_for_turn(session, event, None);
    }

    fn report_for_turn(&self, session: SessionId, event: AgentEvent, turn: Option<&str>) {
        let debt = {
            let mut book = self.lock();
            // A follower can already be waiting for this lock when the next prompt aborts it.
            if let Some(turn) = turn {
                let Some(entry) = book.agents.get_mut(&session) else {
                    return;
                };
                if entry.active_turn.as_deref() != Some(turn) {
                    if !matches!(event, AgentEvent::Working)
                        || entry.ended_turns.contains(turn)
                        || entry.stream_turns.iter().any(|id| id == turn)
                    {
                        return;
                    }
                    entry.finish_turn();
                    if entry.stream_turns.len() == 128 {
                        entry.stream_turns.pop_front();
                    }
                    entry.stream_turns.push_back(turn.to_owned());
                } else if matches!(event, AgentEvent::Stopped(..))
                    && entry.stream_turns.back().is_some_and(|id| id == turn)
                {
                    entry.finish_turn();
                }
            }
            let start = turn.filter(|_| matches!(event, AgentEvent::Working));
            let debt = self.observe(&mut book, session, event);
            if let Some(turn) = start
                && let Some(entry) = book.agents.get_mut(&session)
            {
                entry.active_turn = Some(turn.to_owned());
            }
            debt
        };
        drop(debt);
    }

    /// The session waits for input again after a question and no work.
    pub fn question_closed(&self, session: SessionId) {
        let debt = {
            let mut book = self.lock();
            let Some(entry) = book.agents.get_mut(&session) else {
                return;
            };
            entry.node.question_closed();
            self.settle(&mut book, session, Change::Updated)
        };
        drop(debt);
    }

    /// The user is closing the session or its card.
    pub fn close_requested(&self, session: SessionId) {
        let debt = {
            let mut book = self.lock();
            let Some(entry) = book.agents.get_mut(&session).filter(|entry| !entry.ended()) else {
                return;
            };
            if between_runs(entry) {
                let ended = AgentEvent::Ended(Reason::ClosedByUser);
                self.apply(&mut book, session, ended)
            } else {
                entry.closing = Some(Reason::ClosedByUser);
                None
            }
        };
        drop(debt);
    }

    /// A session is confirmed over: an agent's, or a plain terminal's.
    /// `output` is what a headless run printed.
    pub fn session_ended(&self, session: SessionId, code: Option<u32>, output: Option<String>) {
        let (debt, held) = {
            let mut book = self.lock();
            book.senders.remove(&session);
            // Agent ends prune in apply. A plain terminal has no node.
            if !book.agents.contains_key(&session) {
                self.prune(&mut book, Some(session));
                return;
            }
            self.exited(&mut book, session, code, output)
        };
        drop(debt);
        if let Some((token, held)) = held {
            let calls = self.clone();
            tokio::spawn(async move {
                if let Err(error) = calls.resume(&token, held, true).await {
                    warn!(code = error.code(), "held messages did not start a run");
                }
            });
        }
    }

    // Inside.

    fn lock(&self) -> MutexGuard<'_, Book> {
        self.shared
            .book
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn now(&self) -> u64 {
        let (epoch, at) = self.shared.epoch;
        epoch.saturating_add(u64::try_from(at.elapsed().as_millis()).unwrap_or(u64::MAX))
    }

    /// Queues a link write. Only an agent about to open waits for its end.
    fn write(&self, write: LinkWrite) -> Saved {
        let (done, saved) = oneshot::channel();
        // The writer lives as long as this sender.
        let _ = self.shared.links.send((write, done));
        saved
    }

    fn caller(&self, session: SessionId) -> Result<CallerTerminal, CallError> {
        self.shared
            .terminals
            .terminal(session)
            .ok_or(CallError::NotInSession)
    }

    async fn worker_clis(&self, host: &HostRef) -> Result<Vec<WorkerCli>, CallError> {
        self.shared
            .launcher
            .worker_clis(host)
            .await
            .map_err(CallError::Failed)
    }

    fn adapter(
        &self,
        cli: AgentCli,
        session: SessionId,
    ) -> Result<Arc<dyn AgentAdapter>, CallError> {
        let shared = Arc::downgrade(&self.shared);
        // By session: what an earlier run says late finds no node.
        let events: AgentEvents = Arc::new(move |event, turn| {
            if let Some(shared) = shared.upgrade() {
                AgentCalls { shared }.report_for_turn(session, event, turn);
            }
        });
        self.shared
            .launcher
            .adapter(cli, events)
            .map_err(CallError::CliUnavailable)
    }

    /// Reads the root folder's limits file, on every start.
    async fn limits(&self, host: &HostRef, root: Option<&str>) -> Result<Limits, CallError> {
        let Some(root) = root else {
            return Err(CallError::Config(
                "The folder of the root agent is not known.".into(),
            ));
        };
        let config = |why: String| CallError::Config(format!("{root}: {why}"));
        let fs = self.shared.files.open(host).await;
        let fs = fs.map_err(|e| config(e.to_string()))?;
        let fs = fs.bind_root(root).await;
        let fs = fs.map_err(|e| config(e.to_string()))?;
        let separator = match fs.family() {
            OsFamily::Posix => '/',
            OsFamily::Windows => '\\',
        };
        let [folder, name] = LIMITS_FILE;
        let path = format!(
            "{}{separator}{folder}{separator}{name}",
            root.trim_end_matches(separator)
        );
        let broken = |why: String| CallError::Config(format!("{path}: {why}"));
        match limits_text(fs.as_ref(), root, &path)
            .await
            .map_err(broken)?
        {
            Some(text) => limits::parse(&text).map_err(|e| broken(e.to_string())),
            None => Ok(Limits::default()),
        }
    }

    /// Takes what a CLI reported.
    fn observe(&self, book: &mut Book, session: SessionId, event: AgentEvent) -> Option<Arc<Debt>> {
        // Nothing a process says counts once it has exited.
        let entry = book
            .agents
            .get_mut(&session)
            .filter(|entry| !entry.exited)?;
        if matches!(event, AgentEvent::Started(_)) && !entry.started {
            entry.started = true;
            if entry.task.is_some() {
                self.deliver_task(entry);
            }
        }
        let event = match (event, &entry.closing) {
            // The turn a CLI reports as it is closed is part of the end.
            (AgentEvent::Stopped(..), Some(_)) => return None,
            (AgentEvent::Ended(_), Some(reason)) => AgentEvent::Ended(reason.clone()),
            (event, _) => event,
        };
        if entry.node.headless {
            match event {
                // The exit of the process ends a headless turn.
                AgentEvent::Stopped(reason, answer) => {
                    entry.hook_result = Some((reason, answer));
                    return None;
                }
                // A headless run cannot ask.
                AgentEvent::Asking => return None,
                _ => {}
            }
        }
        self.apply(book, session, event)
    }

    /// Changes a node's state and tells who must know. The caller drops the
    /// debt once the lock is free.
    fn apply(&self, book: &mut Book, session: SessionId, event: AgentEvent) -> Option<Arc<Debt>> {
        let now = self.now();
        let entry = book.agents.get_mut(&session)?;
        // A reported stop can still have a hook to collect its texts, but
        // only until the next turn starts, even when that turn has no name.
        if entry.node.state == CallState::Idle
            && matches!(event, AgentEvent::Working | AgentEvent::Asking)
        {
            entry.finish_turn();
        }
        let change = entry.node.apply(event, now);
        match change {
            Change::Unchanged => return None,
            Change::Conversation => drop(self.write(LinkWrite::Put(entry.link()))),
            Change::Stopped => entry.turns += 1,
            Change::Ended => {
                entry.adapter.close();
                entry.turns += 1;
                entry.open = false;
                entry.task = None;
            }
            Change::Updated => {}
        }
        let debt = self.settle(book, session, change);
        if change == Change::Ended {
            self.prune(book, None);
        }
        debt
    }

    /// Completes the waits on a node that is no longer busy, and owes its
    /// opener the report of a stop or an end.
    fn settle(&self, book: &mut Book, session: SessionId, change: Change) -> Option<Arc<Debt>> {
        let (token, parent, debt) = book.agents.get(&session).and_then(|entry| {
            if entry.node.state.is_busy() {
                return None;
            }
            let token = entry.node.token.clone();
            let parent = entry.node.parent;
            let report = entry
                .node
                .last_stop
                .as_ref()
                .filter(|_| matches!(change, Change::Stopped | Change::Ended));
            let opener = parent.and_then(|parent| book.agents.get(&parent));
            let debt =
                opener
                    .filter(|opener| !opener.ended())
                    .zip(report)
                    .map(|(opener, report)| {
                        let id = book.shown(token.as_str(), parent);
                        Arc::new(Debt {
                            calls: self.clone(),
                            opener: opener.node.token.clone(),
                            text: report.message(&id),
                            paid: AtomicBool::new(false),
                        })
                    });
            Some((token, parent, debt))
        })?;
        let now = self.now();
        let woken: Vec<u64> = book
            .waits
            .iter()
            .filter(|(_, wait)| wait.watch.contains(&token))
            .map(|(key, _)| *key)
            .collect();
        let waits: Vec<Waiting> = woken
            .into_iter()
            .filter_map(|key| book.waits.remove(&key))
            .collect();
        if let Some(entry) = book.agents.get(&session) {
            for wait in waits {
                let own = Some(wait.caller) == parent;
                let status = book.status(entry, now, Some(wait.caller));
                let _ = wait.done.send(Woken {
                    status,
                    debt: debt.clone().filter(|_| own),
                });
            }
        }
        debt
    }

    /// The end of a process. A headless one ends a turn, and may leave the
    /// held messages for the next.
    fn exited(
        &self,
        book: &mut Book,
        session: SessionId,
        code: Option<u32>,
        output: Option<String>,
    ) -> (Option<Arc<Debt>>, Option<HeldFor>) {
        let Some(entry) = book
            .agents
            .get_mut(&session)
            .filter(|entry| !entry.ended() && !entry.exited)
        else {
            return (None, None);
        };
        entry.open = false;
        entry.exited = true;
        // The run is over, also when its terminal's open has yet to return.
        entry.resuming = false;
        if let Some(reason) = entry.closing.take() {
            return (self.apply(book, session, AgentEvent::Ended(reason)), None);
        }
        if !entry.node.headless {
            let ended = AgentEvent::Ended(Reason::Exited(code));
            return (self.apply(book, session, ended), None);
        }
        entry.discard_task();
        if entry.node.state == CallState::Idle {
            return (None, None);
        }
        let hook = entry.hook_result.take();
        let decoded = entry
            .adapter
            .headless_output(output, entry.node.conversation.as_deref());
        let answer = match decoded {
            Ok(decoded) => {
                if let Some(reference) = decoded.conversation {
                    drop(self.apply(book, session, AgentEvent::Started(reference)));
                }
                decoded.answer
            }
            Err(detail) if code == Some(0) => Err(detail),
            // A crash can leave truncated output. Keep the process status.
            Err(_) => Ok(None),
        };
        let stopped = match (code, hook, answer) {
            (Some(0), hook, Ok(output)) => {
                let answer = hook
                    .and_then(|(_, answer)| answer)
                    .filter(|s| !s.is_empty());
                AgentEvent::Stopped(
                    Reason::Finished,
                    answer.or_else(|| output.filter(|s| !s.is_empty())),
                )
            }
            (_, Some((Reason::Error(detail), _)), _) if !detail.is_empty() => {
                AgentEvent::Stopped(Reason::Error(detail), None)
            }
            (_, _, Err(detail)) => AgentEvent::Stopped(Reason::Error(detail), None),
            _ => {
                let detail = code.map_or_else(
                    || "the process ended without an exit code".to_owned(),
                    |code| format!("exit code {code}"),
                );
                AgentEvent::Stopped(Reason::Error(detail), None)
            }
        };
        let debt = self.apply(book, session, stopped);
        let held = book
            .agents
            .get_mut(&session)
            .filter(|entry| !entry.node.held.is_empty())
            .map(|entry| {
                entry.resuming = true;
                let held = std::mem::take(&mut entry.node.held);
                (entry.node.token.clone(), held)
            });
        (debt, held)
    }

    /// Drops what nobody needs: the link of an ended agent once no worker
    /// hangs from it, and its result once its opener is over too. `gone` is a
    /// session that has just ended.
    fn prune(&self, book: &mut Book, gone: Option<SessionId>) {
        // Count each link once. Removing a leaf can free only its parent.
        let mut children = HashMap::new();
        let mut ended = Vec::new();
        for entry in book.agents.values() {
            if entry.linked
                && let Some(parent) = entry.node.parent
            {
                *children.entry(parent).or_insert(0usize) += 1;
            }
            if entry.ended() {
                ended.push(entry.node.session);
            }
        }
        for &leaf in &ended {
            let mut next = Some(leaf);
            while let Some(session) = next {
                let Some(entry) = book.agents.get_mut(&session) else {
                    break;
                };
                if !entry.linked || !entry.ended() || children.get(&session).is_some_and(|&n| n > 0)
                {
                    break;
                }
                entry.linked = false;
                drop(self.write(LinkWrite::Delete(session.hex())));
                next = entry.node.parent;
                if let Some(count) = next.and_then(|parent| children.get_mut(&parent)) {
                    *count -= 1;
                }
            }
        }
        // Only a live descendant still needs an ended opener's place.
        let unused: Vec<_> = ended
            .into_iter()
            .filter(|session| self.opener_over(book, book.agents[session].node.parent, gone))
            .collect();
        for session in unused {
            if let Some(entry) = book.agents.get_mut(&session).filter(|entry| entry.linked) {
                entry.kept = false;
                entry.node.answer = None;
                entry.node.last_stop = None;
            } else {
                book.agents.remove(&session);
            }
        }
    }

    fn opener_over(&self, book: &Book, opener: Option<SessionId>, gone: Option<SessionId>) -> bool {
        let Some(opener) = opener else {
            return true;
        };
        match book.agents.get(&opener) {
            Some(entry) => entry.ended(),
            None => gone == Some(opener) || self.shared.terminals.terminal(opener).is_none(),
        }
    }

    /// Sends `text`, which has its sender line, to the agent of `token`.
    async fn post(&self, token: &LaunchToken, text: String) -> Result<Sent, CallError> {
        let channel = {
            let mut book = self.lock();
            let entry = book.find_mut(token).ok_or(CallError::NotFound)?;
            if entry.over() {
                return Err(CallError::NotRunning);
            }
            if !entry.node.headless {
                if !entry.open || entry.task.is_some() {
                    return hold(entry, text);
                }
                Some((entry.node.session, Arc::clone(&entry.order)))
            } else if !between_runs(entry) {
                return queue(entry, text);
            } else if entry.node.conversation.is_none() {
                return Err(CallError::CannotReceive(NO_CONVERSATION.into()));
            } else {
                entry.resuming = true;
                None
            }
        };
        let (calls, token) = (self.clone(), token.clone());
        // Once accepted, it finishes even if the client disconnects: nobody
        // else could tell whether a text it was handing over has arrived.
        let task = if let Some((session, order)) = channel {
            let order = order.lock_owned().await;
            tokio::spawn(async move {
                let _order = order;
                calls.deliver(session, Some(text)).await
            })
        } else {
            tokio::spawn(async move { calls.resume(&token, vec![text], false).await })
        };
        task.await
            .map_err(|error| CallError::Failed(error.to_string()))?
    }

    /// Drain startup or earlier held texts before a new send. The caller owns
    /// this session's order lock, including across retries after a Stop hook.
    async fn deliver(&self, session: SessionId, text: Option<String>) -> Result<Sent, CallError> {
        let mut emptying = text.is_none();
        loop {
            let (adapter, turns, stop_hooks, held) = {
                let mut book = self.lock();
                let entry = book
                    .agents
                    .get_mut(&session)
                    .filter(|entry| entry.running())
                    .ok_or(CallError::NotRunning)?;
                if !emptying
                    && !entry.node.held.is_empty()
                    && entry.node.state != CallState::Idle
                    && let Some(text) = text
                {
                    return hold(entry, text);
                }
                (
                    Arc::clone(&entry.adapter),
                    entry.turns,
                    entry.stop_hooks,
                    entry.node.held.first().cloned(),
                )
            };
            let Some(next) = held.as_ref().or(text.as_ref()) else {
                return Ok(Sent::Delivered);
            };
            let delivery = adapter.deliver(next).await;
            let mut book = self.lock();
            let entry = book
                .agents
                .get_mut(&session)
                .filter(|entry| entry.running())
                .ok_or(CallError::NotRunning)?;
            let same_turn = entry.turns == turns;
            match delivery.map_err(CallError::CannotReceive)? {
                Delivery::Delivered => {
                    if held.is_some() {
                        entry.node.held.remove(0);
                    }
                    if let Some(done) = entry.task.take() {
                        let _ = done.send(Ok(Sent::Delivered));
                    }
                    let finished = entry.node.headless || held.is_none();
                    if same_turn && entry.node.state == CallState::Idle {
                        drop(self.apply(&mut book, session, AgentEvent::Working));
                    }
                    if finished {
                        return Ok(Sent::Delivered);
                    }
                    emptying = true;
                }
                // A hook that could have taken the text ran during delivery.
                Delivery::Hold if !same_turn || entry.stop_hooks != stop_hooks => {}
                Delivery::Hold => {
                    if let Some(text) = text {
                        return hold(entry, text);
                    }
                    check_hold(next)?;
                    if let Some(done) = entry.task.take() {
                        let _ = done.send(Ok(Sent::Held));
                    }
                    return Ok(Sent::Held);
                }
            }
        }
    }

    /// Runs an idle headless worker again with `texts`; the caller set
    /// `resuming`. `held` ones were already accepted, so they are the worker's
    /// again when the run does not start.
    async fn resume(
        &self,
        token: &LaunchToken,
        texts: Vec<String>,
        held: bool,
    ) -> Result<Sent, CallError> {
        let task = texts.join("\n");
        let held = if held { texts } else { Vec::new() };
        let (conversation, cli) = {
            let mut book = self.lock();
            let entry = book.find_mut(token).ok_or(CallError::NotRunning)?;
            if entry.ended() {
                entry.resuming = false;
                return Err(CallError::NotRunning);
            }
            let Some(conversation) = entry.node.conversation.clone() else {
                let debt =
                    self.abort_resume(&mut book, token, held, NO_CONVERSATION.to_owned(), None);
                drop(book);
                drop(debt);
                return Err(CallError::CannotReceive(NO_CONVERSATION.into()));
            };
            (conversation, entry.node.cli)
        };
        // Each run has its own session, and an adapter bound to it.
        let reserved = self.shared.launcher.reserve(Some(token)).and_then(|slot| {
            let adapter = self.adapter(cli, slot.session());
            let adapter = adapter.map_err(|error| error.to_string())?;
            Ok((slot, adapter))
        });
        let (slot, run, before) = {
            let mut book = self.lock();
            let entry = book.find_mut(token).ok_or(CallError::NotRunning)?;
            if entry.ended() {
                entry.resuming = false;
                return Err(CallError::NotRunning);
            }
            let (slot, adapter) = match reserved {
                Ok(reserved) => reserved,
                Err(cause) => {
                    let debt = self.abort_resume(&mut book, token, held, cause.clone(), None);
                    drop(book);
                    drop(debt);
                    return Err(CallError::Failed(cause));
                }
            };
            let before = entry.node.clone();
            entry.adapter = Arc::clone(&adapter);
            entry.exited = false;
            entry.started = false;
            entry.hook_result = None;
            entry.active_turn = None;
            entry.ended_turns.clear();
            entry.stream_turns.clear();
            let intro = entry.intro.clone();
            let run = Run {
                cli: before.cli,
                host: before.host.clone(),
                folder: before.folder.clone().unwrap_or_default(),
                args: Vec::new(),
                intro,
                task,
                resume: Some(conversation),
                headless: true,
                adapter,
                link: self.rekey(&mut book, before.session, slot.session()),
            };
            (slot, run, before)
        };
        let session = slot.session();
        let unopened = match self.open(slot, run).await {
            Ok(receipt) => {
                if let Some(entry) = self
                    .lock()
                    .agents
                    .get_mut(&session)
                    .filter(|entry| !entry.exited)
                {
                    entry.resuming = false;
                }
                return match receipt {
                    None => Ok(Sent::Delivered),
                    Some(done) => done.await.unwrap_or(Err(CallError::NotRunning)),
                };
            }
            Err(unopened) => unopened,
        };
        let (error, cause): (fn(String) -> CallError, String) = match unopened {
            Unopened::Adapter(cause) => (CallError::CannotReceive, cause),
            Unopened::Terminal(cause) => (CallError::Failed, cause),
        };
        let debt = self.abort_resume(
            &mut self.lock(),
            token,
            held,
            cause.clone(),
            Some((session, &before)),
        );
        drop(debt);
        Err(error(cause))
    }

    /// Undoes a headless resume that could not start, waking waits and telling
    /// the opener when an accepted message or pending close requires it.
    fn abort_resume(
        &self,
        book: &mut Book,
        token: &LaunchToken,
        held: Vec<String>,
        cause: String,
        rekeyed: Option<(SessionId, &AgentNode)>,
    ) -> Option<Arc<Debt>> {
        // A run that already exited no longer owns the reservation.
        let entry = match rekeyed {
            Some((session, _)) => book
                .agents
                .get_mut(&session)
                .filter(|entry| !entry.exited && !entry.ended()),
            None => book.find_mut(token),
        }?;
        entry.resuming = false;
        let closing = entry.closing.take();
        entry.discard_task();
        entry.node.held.splice(..0, held);
        let session = if let Some((from, before)) = rekeyed {
            entry.node.restore_turn(before);
            // Back at the run that had exited.
            entry.exited = true;
            drop(self.rekey(book, from, before.session));
            before.session
        } else {
            entry.node.session
        };
        if let Some(reason) = closing {
            return self.apply(book, session, AgentEvent::Ended(reason));
        }
        let entry = book.agents.get_mut(&session)?;
        if entry.node.held.is_empty() {
            self.settle(book, session, Change::Updated)
        } else {
            entry.node.held.clear();
            self.fail_turn(book, session, cause)
        }
    }

    /// Reports a turn that could not start.
    fn fail_turn(&self, book: &mut Book, session: SessionId, cause: String) -> Option<Arc<Debt>> {
        drop(self.apply(book, session, AgentEvent::Working));
        let stopped = AgentEvent::Stopped(Reason::Error(cause), None);
        self.apply(book, session, stopped)
    }

    /// Moves a headless worker to the session of its next run: its node, the
    /// parent of what it opened and the links.
    fn rekey(&self, book: &mut Book, from: SessionId, to: SessionId) -> Saved {
        if let Some(mut entry) = book.agents.remove(&from) {
            entry.node.session = to;
            book.agents.insert(to, entry);
        }
        for entry in book.agents.values_mut() {
            if entry.node.parent == Some(from) {
                entry.node.parent = Some(to);
            }
        }
        self.write(LinkWrite::Move(from.hex(), to.hex()))
    }

    /// Opens one run in the slot's session.
    async fn open(&self, slot: Box<dyn WorkerSlot>, run: Run) -> Result<Option<Receipt>, Unopened> {
        let session = slot.session();
        link_saved(run.link).await.map_err(Unopened::Terminal)?;
        let program = slot.program(run.cli, &run.host, &run.folder).await;
        let program = program.map_err(Unopened::Terminal)?;
        let ctx = LaunchCtx {
            session,
            token: slot.token(),
            host: run.host,
            folder: run.folder,
            program: program.program,
            helper: program.helper,
            user_args: run.args,
            intro: run.intro,
            task: Some(run.task),
            headless: run.headless,
            resume: run.resume,
        };
        let parts = run.adapter.launch(&ctx).await.map_err(Unopened::Adapter)?;
        let mut receipt = None;
        let debt = {
            let mut book = self.lock();
            let Some(entry) = book
                .agents
                .get_mut(&session)
                .filter(|entry| !entry.ended() && !entry.exited)
            else {
                return Err(Unopened::Terminal(CallError::NotRunning.to_string()));
            };
            // Sends during launch are already held. No hook or sender may
            // take them before the launch task reaches the channel.
            if !parts.task_in_args
                && let Some(task) = &ctx.task
            {
                let (done, result) = oneshot::channel();
                entry.node.held.insert(0, task.clone());
                entry.task = Some(done);
                receipt = Some(result);
            }
            // A headless run works as soon as its process starts.
            if run.headless {
                self.apply(&mut book, session, AgentEvent::Working)
            } else {
                None
            }
        };
        drop(debt);
        slot.open(ctx, parts).await.map_err(Unopened::Terminal)?;
        let close = {
            let mut book = self.lock();
            let Some(entry) = book
                .agents
                .get_mut(&session)
                .filter(|entry| !entry.exited && !entry.ended())
            else {
                return Ok(receipt);
            };
            entry.open = true;
            if entry.started || entry.task.is_none() {
                self.deliver_task(entry);
            }
            entry.closing.is_some()
        };
        // The close was asked for while it opened.
        if close {
            self.shared.terminals.close(session);
        }
        Ok(receipt)
    }

    /// The later of open and `SessionStart` releases the startup queue.
    fn deliver_task(&self, entry: &Entry) {
        if !entry.running()
            || entry.node.held.is_empty()
            || (entry.node.headless && entry.task.is_none())
        {
            return;
        }
        let session = entry.node.session;
        let order = Arc::clone(&entry.order);
        let calls = self.clone();
        tokio::spawn(async move {
            let _order = order.lock().await;
            if let Err(error) = calls.deliver(session, None).await {
                calls.fail_launch(session, error);
            }
        });
    }

    /// Ends a worker whose first run did not open, unless that run did start
    /// and its exit has already ended the turn.
    fn fail_start(&self, session: SessionId, cause: String) {
        let debt = {
            let mut book = self.lock();
            if book.agents.get(&session).is_some_and(|entry| entry.exited) {
                return;
            }
            self.apply(&mut book, session, AgentEvent::Ended(Reason::Error(cause)))
        };
        drop(debt);
    }

    /// Closes the terminal of a worker whose task did not arrive. The end is
    /// reported once it is confirmed.
    fn fail_launch(&self, session: SessionId, error: CallError) {
        let cause = error.to_string();
        {
            let mut book = self.lock();
            let run = book.agents.get_mut(&session);
            let Some(entry) = run.filter(|entry| entry.running()) else {
                return;
            };
            // A follow-up that failed stays held for its Stop hook.
            let Some(done) = entry.task.take() else {
                return;
            };
            entry.node.held.remove(0);
            let _ = done.send(Err(error));
            entry.closing = Some(Reason::Error(cause.clone()));
        }
        if !self.shared.terminals.close(session) {
            let ended = AgentEvent::Ended(Reason::Error(cause));
            let debt = self.apply(&mut self.lock(), session, ended);
            drop(debt);
        }
    }

    #[cfg(test)]
    fn registered_waits(&self) -> usize {
        self.lock().waits.len()
    }

    #[cfg(test)]
    async fn flush_links(&self) {
        let _ = self.write(LinkWrite::Flush).await;
    }
}

/// The bytes of `text` as a JSON string.
fn json_len(text: &str) -> usize {
    serde_json::to_string(text).map_or(usize::MAX, |json| json.len())
}

/// Whether a hook that prints `stdout` gets its reply line through.
fn reply_fits(stdout: &str) -> bool {
    json_len(stdout).saturating_add(REPLY_FIELDS) <= MAX_LINE
}

/// Queues `text` for the hook that ends the turn, unless no reply could carry
/// it: the hook prints it as a JSON string, which the reply line escapes again.
fn hold(entry: &mut Entry, text: String) -> Result<Sent, CallError> {
    check_hold(&text)?;
    queue(entry, text)
}

fn check_hold(text: &str) -> Result<(), CallError> {
    let printed = serde_json::to_string(text).map_or(usize::MAX, |json| json_len(&json));
    if printed.saturating_add(ADAPTER_ROOM) > MAX_LINE {
        return Err(CallError::TooLarge);
    }
    Ok(())
}

/// Queues `text` for the end of the turn, unless the worker holds as many
/// messages, or as much as one request carries, already.
fn queue(entry: &mut Entry, text: String) -> Result<Sent, CallError> {
    let held = &entry.node.held;
    // Joined by LFs, as a headless run takes them.
    let bytes: usize = held.iter().chain([&text]).map(|one| one.len() + 1).sum();
    if held.len() >= HELD_MESSAGES || bytes > MAX_LINE + 1 {
        return Err(CallError::HeldFull);
    }
    entry.node.held.push(text);
    Ok(Sent::Held)
}

/// The adapter's reply to `hook` with as many of `held`, from the first, as
/// one reply line takes, and how many those are.
fn fitted_reply(
    adapter: &dyn AgentAdapter,
    hook: &Hook,
    intro: &str,
    held: &[String],
) -> Result<(HookReply, usize), String> {
    let reply = adapter.hook(hook, intro, held)?;
    if reply_fits(&reply.stdout) {
        return Ok((reply, held.len()));
    }
    // The first `fit` messages have room, the first `over` do not.
    let (mut best, mut fit, mut over) = (adapter.hook(hook, intro, &[])?, 0, held.len());
    while over - fit > 1 {
        let count = fit.midpoint(over);
        let reply = adapter.hook(hook, intro, &held[..count])?;
        if reply_fits(&reply.stdout) {
            (best, fit) = (reply, count);
        } else {
            over = count;
        }
    }
    Ok((best, fit))
}

/// An idle headless worker with no run starting: no process to close or to
/// take a message.
fn between_runs(entry: &Entry) -> bool {
    entry.node.headless && entry.node.state == CallState::Idle && !entry.resuming
}

/// The limits file below `root`, `None` when there is none.
async fn limits_text(fs: &dyn ProjectFs, root: &str, path: &str) -> Result<Option<String>, String> {
    let root = fs.canonicalize(root).await;
    let root = root.map_err(|e| format!("the folder of the root agent cannot be read: {e}"))?;
    let resolved = match fs.canonicalize(path).await {
        Err(FsError::NotFound(_)) => return Ok(None),
        other => other.map_err(|e| e.to_string())?,
    };
    let parse = |text: &str| HostPath::parse(fs.family(), text).map_err(|e| e.to_string());
    if !parse(&resolved)?.within(&parse(&root)?) {
        return Err("it leads outside the folder of the root agent".into());
    }
    // A server may resolve a path that is not there.
    let handle = match fs.open_read(&resolved).await {
        Err(FsError::NotFound(_)) => return Ok(None),
        other => other.map_err(|e| e.to_string())?,
    };
    let bytes = bounded(handle.as_ref()).await;
    let closed = handle.close().await;
    let bytes = bytes?;
    closed.map_err(|e| e.to_string())?;
    String::from_utf8(bytes)
        .map(Some)
        .map_err(|_| "it is not UTF-8".into())
}

async fn bounded(handle: &dyn ProjectReadHandle) -> Result<Vec<u8>, String> {
    let stat = handle.stat().await.map_err(|e| e.to_string())?;
    if stat.entry.kind != EntryKind::File {
        return Err("it is not a file".into());
    }
    match stat.known_size {
        Some(size) if size <= MAX_LIMITS_BYTES => {
            handle.read_at(0, size).await.map_err(|e| e.to_string())
        }
        _ => Err(format!("it is over {MAX_LIMITS_BYTES} bytes")),
    }
}

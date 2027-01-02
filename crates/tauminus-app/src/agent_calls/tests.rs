// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Races are made with gates a fake waits at, never with timers. Every test
//! runs on a paused clock.

#![allow(
    clippy::assert_is_empty,
    reason = "assert_eq! on a list needs a typed empty array; is_empty reads better"
)]

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tauminus_domain::agent_call::{AgentEvent, CallState, Reason};
use tauminus_domain::agent_call_wire::MAX_LINE;
use tauminus_domain::agent_launch::{AgentCli, LaunchToken};
use tauminus_domain::{HostRef, OsFamily, SessionId};
use tokio::sync::Semaphore;
use tokio::task::yield_now;

use super::*;
use crate::ports::{
    AgentEvents, BoxFuture, CallerTerminal, Delivery, EntryKind, FsError, FsStat, HostAction,
    LaunchCtx, LaunchParts, ProjectFs, ProjectReadHandle, ProjectStage, RemoteEntry, WorkerCli,
    WorkerProgram, WorkerSlot,
};
use crate::state::{MAX_AGENT_LINKS, MemoryStateStore, StateStore};

const LIMITS: &str = "/src/shop/.tauminus/agents.yaml";

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap()
}

/// Lets every spawned task run as far as it can.
async fn settle() {
    for _ in 0..100 {
        yield_now().await;
    }
}

/// Holds a fake until the test lets it go.
struct Gate {
    closed: AtomicBool,
    arrived: AtomicUsize,
    permits: Semaphore,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            closed: AtomicBool::new(false),
            arrived: AtomicUsize::new(0),
            permits: Semaphore::new(0),
        }
    }
}

impl Gate {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
    }

    async fn pass(&self) {
        if self.closed.load(Ordering::SeqCst) {
            self.arrived.fetch_add(1, Ordering::SeqCst);
            self.permits.acquire().await.unwrap().forget();
        }
    }

    async fn holds(&self, count: usize) {
        for _ in 0..1000 {
            if self.arrived.load(Ordering::SeqCst) >= count {
                return;
            }
            yield_now().await;
        }
        panic!("nothing came to the gate");
    }

    fn release(&self, count: usize) {
        self.permits.add_permits(count);
    }
}

#[derive(Default)]
struct Terminals {
    live: Mutex<HashMap<SessionId, CallerTerminal>>,
    screens: Mutex<HashMap<SessionId, Result<String, String>>>,
    screen_reads: Mutex<Vec<(SessionId, bool)>>,
    closed: Mutex<Vec<SessionId>>,
}

impl Terminals {
    fn run(&self, session: SessionId) {
        let terminal = CallerTerminal {
            host: HostRef::Local,
            folder: Some("/src/shop".into()),
        };
        lock(&self.live).insert(session, terminal);
    }
}

impl CallTerminals for Terminals {
    fn terminal(&self, session: SessionId) -> Option<CallerTerminal> {
        lock(&self.live).get(&session).cloned()
    }

    fn screen_text(&self, session: SessionId, asking: bool) -> Result<String, String> {
        lock(&self.screen_reads).push((session, asking));
        lock(&self.screens)
            .get(&session)
            .cloned()
            .unwrap_or_else(|| Err("no screen".into()))
    }

    fn close(&self, session: SessionId) -> bool {
        lock(&self.closed).push(session);
        lock(&self.live).contains_key(&session)
    }
}

/// What every adapter of a test shares.
#[derive(Default)]
struct Adapters {
    created: AtomicUsize,
    launches: Mutex<Vec<LaunchCtx>>,
    events: Mutex<Vec<AgentEvents>>,
    /// Each delivery: which adapter, and the text.
    delivered: Mutex<Vec<(usize, String)>>,
    replies: Mutex<VecDeque<Result<Delivery, String>>>,
    deliver_gate: Gate,
    launch_gate: Gate,
    task_not_in_args: AtomicBool,
    launch_error: Mutex<Option<String>>,
    hook_held: Mutex<Vec<Vec<String>>>,
    /// Runs once, inside the next `Stop` hook.
    during_stop: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

struct Adapter {
    index: usize,
    all: Arc<Adapters>,
}

impl AgentAdapter for Adapter {
    fn launch<'a>(&'a self, ctx: &'a LaunchCtx) -> BoxFuture<'a, Result<LaunchParts, String>> {
        lock(&self.all.launches).push(ctx.clone());
        let error = lock(&self.all.launch_error).clone();
        let task_in_args = !self.all.task_not_in_args.load(Ordering::SeqCst);
        Box::pin(async move {
            self.all.launch_gate.pass().await;
            match error {
                Some(error) => Err(error),
                None => Ok(LaunchParts {
                    task_in_args,
                    ..LaunchParts::default()
                }),
            }
        })
    }

    fn hook(&self, hook: &Hook, intro: &str, held: &[String]) -> Result<HookReply, String> {
        lock(&self.all.hook_held).push(held.to_vec());
        if hook.event == "Stop" {
            let during = lock(&self.all.during_stop).take();
            if let Some(during) = during {
                during();
            }
        }
        let text = |key: &str| hook.payload[key].as_str().map(str::to_owned);
        let mut reply = HookReply::default();
        reply.turn = text("turn");
        reply.event = match hook.event.as_str() {
            "SessionStart" => {
                reply.stdout = intro.to_owned();
                text("session_id").map(AgentEvent::Started)
            }
            "UserPromptSubmit" => Some(AgentEvent::Working),
            "PermissionRequest" => Some(AgentEvent::Asking),
            "Stop" => {
                reply.stdout = held.join("\n");
                Some(AgentEvent::Stopped(
                    Reason::Finished,
                    text("last_assistant_message"),
                ))
            }
            "Interrupt" => Some(AgentEvent::Stopped(Reason::Esc, None)),
            "Broken" => return Err("SECRET-PAYLOAD".into()),
            _ => None,
        };
        Ok(reply)
    }

    fn deliver<'a>(&'a self, text: &'a str) -> BoxFuture<'a, Result<Delivery, String>> {
        Box::pin(async move {
            self.all.deliver_gate.pass().await;
            lock(&self.all.delivered).push((self.index, text.to_owned()));
            lock(&self.all.replies)
                .pop_front()
                .unwrap_or(Ok(Delivery::Delivered))
        })
    }
}

impl Adapters {
    fn adapter(self: &Arc<Self>, events: AgentEvents) -> Arc<dyn AgentAdapter> {
        lock(&self.events).push(events);
        Arc::new(Adapter {
            index: self.created.fetch_add(1, Ordering::SeqCst),
            all: Arc::clone(self),
        })
    }
}

struct Launcher {
    terminals: Arc<Terminals>,
    adapters: Arc<Adapters>,
    clis: Mutex<Vec<WorkerCli>>,
    reserved: Mutex<Vec<(LaunchToken, SessionId)>>,
    /// Tokens the next new workers get, before the numbered ones.
    tokens: Mutex<VecDeque<LaunchToken>>,
    workers: AtomicUsize,
    /// No session can be reserved.
    full: AtomicBool,
    open_gate: Arc<Gate>,
    open_error: Arc<Mutex<Option<String>>>,
}

struct Slot {
    cli: AgentCli,
    adapters: Arc<Adapters>,
    session: SessionId,
    token: LaunchToken,
    terminals: Arc<Terminals>,
    gate: Arc<Gate>,
    error: Arc<Mutex<Option<String>>>,
}

impl WorkerSlot for Slot {
    fn session(&self) -> SessionId {
        self.session
    }

    fn token(&self) -> LaunchToken {
        self.token.clone()
    }

    fn adapter(&self, events: AgentEvents) -> Result<Arc<dyn AgentAdapter>, String> {
        Ok(self.adapters.adapter(events))
    }

    fn program<'a>(&'a mut self, _folder: &'a str) -> BoxFuture<'a, Result<WorkerProgram, String>> {
        Box::pin(async move {
            Ok(WorkerProgram {
                program: format!("/bin/{}", self.cli.command().unwrap()),
                helper: "/bin/tauminus".into(),
            })
        })
    }

    fn open(
        self: Box<Self>,
        _ctx: LaunchCtx,
        _parts: LaunchParts,
    ) -> BoxFuture<'static, Result<(), String>> {
        // The session is there as soon as the process is, before this returns.
        self.terminals.run(self.session);
        Box::pin(async move {
            self.gate.pass().await;
            let error = lock(&self.error).clone();
            error.map_or(Ok(()), Err)
        })
    }
}

impl WorkerLauncher for Launcher {
    fn worker_clis<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Vec<WorkerCli>, String>> {
        let clis = lock(&self.clis).clone();
        Box::pin(async move { Ok(clis) })
    }

    fn reserve(
        &self,
        _: &HostRef,
        cli: AgentCli,
        args: &[String],
        token: Option<&LaunchToken>,
    ) -> Result<Box<dyn WorkerSlot>, CallError> {
        if args.iter().any(|word| word == "--yolo") {
            return Err(CallError::Invalid("--yolo".into()));
        }
        if self.full.load(Ordering::SeqCst) {
            return Err(CallError::Failed("no session can open".into()));
        }
        let mut reserved = lock(&self.reserved);
        let token = token.cloned().unwrap_or_else(|| {
            lock(&self.tokens).pop_front().unwrap_or_else(|| {
                let n = self.workers.fetch_add(1, Ordering::SeqCst) + 1;
                LaunchToken::from_bytes([u8::try_from(n).unwrap(); 16])
            })
        });
        let session = SessionId::new((reserved.len() as u128 + 1) << 64);
        reserved.push((token.clone(), session));
        Ok(Box::new(Slot {
            cli,
            adapters: Arc::clone(&self.adapters),
            session,
            token,
            terminals: Arc::clone(&self.terminals),
            gate: Arc::clone(&self.open_gate),
            error: Arc::clone(&self.open_error),
        }))
    }
}

/// The files of this computer, as far as the limits file goes.
#[derive(Default)]
struct Files {
    contents: Mutex<BTreeMap<String, Vec<u8>>>,
    reads: Mutex<Vec<String>>,
    gate: Gate,
    denied: AtomicBool,
    /// Resolves a path that is not there, as an SFTP server may.
    resolves_missing: AtomicBool,
}

struct Disk(Arc<Files>);

impl HostFs for Disk {
    fn open<'a>(
        &'a self,
        _host: &'a HostRef,
    ) -> BoxFuture<'a, Result<Arc<dyn ProjectFs>, FsError>> {
        let files = Arc::clone(&self.0);
        Box::pin(async move { Ok(Arc::new(Disk(files)) as Arc<dyn ProjectFs>) })
    }
}

struct Handle(Vec<u8>);

fn stat_of(len: usize) -> FsStat {
    FsStat {
        entry: RemoteEntry {
            name: "agents.yaml".into(),
            kind: EntryKind::File,
            size: len as u64,
            modified: None,
            mode: None,
            uid: None,
            gid: None,
            owner: None,
            group: None,
        },
        known_size: Some(len as u64),
        hard_links: None,
    }
}

impl ProjectReadHandle for Handle {
    fn stat(&self) -> BoxFuture<'_, Result<FsStat, FsError>> {
        Box::pin(async move { Ok(stat_of(self.0.len())) })
    }

    fn read_at(&self, offset: u64, len: u64) -> BoxFuture<'_, Result<Vec<u8>, FsError>> {
        let from = usize::try_from(offset).unwrap().min(self.0.len());
        let to = from
            .saturating_add(usize::try_from(len).unwrap())
            .min(self.0.len());
        Box::pin(async move { Ok(self.0[from..to].to_vec()) })
    }
}

impl ProjectFs for Disk {
    fn bind_root(
        self: Arc<Self>,
        _root: &str,
    ) -> BoxFuture<'_, Result<Arc<dyn ProjectFs>, FsError>> {
        Box::pin(async move { Ok(self as Arc<dyn ProjectFs>) })
    }

    fn family(&self) -> OsFamily {
        OsFamily::Posix
    }

    fn canonicalize<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Result<String, FsError>> {
        let found = path == "/src/shop"
            || self.0.resolves_missing.load(Ordering::SeqCst)
            || lock(&self.0.contents).contains_key(path);
        Box::pin(async move {
            found
                .then(|| path.to_owned())
                .ok_or_else(|| FsError::NotFound(path.to_owned()))
        })
    }

    fn open_read<'a>(
        &'a self,
        path: &'a str,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectReadHandle>, FsError>> {
        Box::pin(async move {
            self.0.gate.pass().await;
            lock(&self.0.reads).push(path.to_owned());
            if self.0.denied.load(Ordering::SeqCst) {
                return Err(FsError::PermissionDenied(path.to_owned()));
            }
            let bytes = lock(&self.0.contents).get(path).cloned();
            bytes
                .map(|bytes| Box::new(Handle(bytes)) as Box<dyn ProjectReadHandle>)
                .ok_or_else(|| FsError::NotFound(path.to_owned()))
        })
    }

    fn stat<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        unreachable!()
    }

    fn lstat<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<FsStat, FsError>> {
        unreachable!()
    }

    fn list<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<Vec<RemoteEntry>, FsError>> {
        unreachable!()
    }

    fn probe_writable<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }

    fn staged_write_actions(&self, _: &str, _: u64, _: Option<u32>) -> Vec<HostAction> {
        unreachable!()
    }

    fn write_staged<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
        _: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        unreachable!()
    }

    fn copy_to_staged<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
        _: Option<u32>,
    ) -> BoxFuture<'a, Result<Box<dyn ProjectStage>, FsError>> {
        unreachable!()
    }

    fn rename_no_replace<'a>(
        &'a self,
        _: &'a str,
        _: &'a str,
    ) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }

    fn rename_replace<'a>(&'a self, _: &'a str, _: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }

    fn mkdir<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }

    fn create_empty_file<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Result<(), FsError>> {
        unreachable!()
    }
}

fn both(cli: AgentCli) -> WorkerCli {
    WorkerCli {
        cli,
        tui: true,
        headless: true,
    }
}

struct World {
    calls: AgentCalls,
    terminals: Arc<Terminals>,
    adapters: Arc<Adapters>,
    launcher: Arc<Launcher>,
    files: Arc<Files>,
    store: Arc<MemoryStateStore>,
}

fn world() -> World {
    let terminals = Arc::new(Terminals::default());
    let adapters = Arc::new(Adapters::default());
    let launcher = Arc::new(Launcher {
        terminals: Arc::clone(&terminals),
        adapters: Arc::clone(&adapters),
        clis: Mutex::new(vec![both(AgentCli::ClaudeCode), both(AgentCli::Codex)]),
        reserved: Mutex::default(),
        tokens: Mutex::default(),
        workers: AtomicUsize::new(0),
        full: AtomicBool::new(false),
        open_gate: Arc::default(),
        open_error: Arc::default(),
    });
    let files = Arc::new(Files::default());
    let store = Arc::new(MemoryStateStore::new());
    let calls = AgentCalls::new(
        Arc::clone(&launcher) as Arc<dyn WorkerLauncher>,
        Arc::clone(&terminals) as Arc<dyn CallTerminals>,
        Arc::new(Disk(Arc::clone(&files))),
        Arc::clone(&store) as Arc<dyn StateStore>,
    );
    World {
        calls,
        terminals,
        adapters,
        launcher,
        files,
        store,
    }
}

fn request(cli: &str, headless: bool, task: &str) -> StartRequest {
    StartRequest {
        cli: cli.into(),
        headless,
        folder: "/src/shop".into(),
        task: task.into(),
        args: Vec::new(),
        worktree: None,
    }
}

/// A plain terminal; `n` picks its short ID, `a0000000` for 0.
fn shell_id(n: u8) -> SessionId {
    SessionId::new(u128::from(0xa0 + n) << 120)
}

impl World {
    fn shell(&self) -> SessionId {
        let id = shell_id(0);
        self.terminals.run(id);
        id
    }

    /// A New agent launch with calls on, idle.
    async fn root(&self, n: u8) -> SessionId {
        let session = shell_id(0x10 + n);
        self.terminals.run(session);
        let agent = NewAgent {
            session,
            token: LaunchToken::from_bytes([0xe0 + n; 16]),
            cli: AgentCli::ClaudeCode,
            host: HostRef::Local,
            folder: Some("/src/shop".into()),
        };
        self.calls
            .register(agent, |events| Ok(self.adapters.adapter(events)))
            .await
            .unwrap();
        self.hook(
            session,
            "SessionStart",
            json!({"session_id": format!("root{n}")}),
        )
        .await;
        session
    }

    async fn start(&self, caller: SessionId, task: &str) -> String {
        let id = self
            .calls
            .start(caller, request("codex", false, task))
            .await
            .unwrap();
        settle().await;
        id
    }

    async fn headless(&self, caller: SessionId, task: &str) -> String {
        let id = self
            .calls
            .start(caller, request("codex", true, task))
            .await
            .unwrap();
        settle().await;
        id
    }

    /// The latest session of worker `id`.
    fn session(&self, id: &str) -> SessionId {
        lock(&self.launcher.reserved)
            .iter()
            .rev()
            .find(|(token, _)| token.as_str().starts_with(id))
            .unwrap()
            .1
    }

    async fn hook(&self, session: SessionId, event: &str, payload: Value) -> HookReply {
        let cli = if session.get() >> 120 >= 0xb0 {
            "claude"
        } else {
            "codex"
        };
        let hook = Hook {
            event: event.into(),
            payload,
            env: BTreeMap::new(),
        };
        let reply = self.calls.hook(session, cli, &hook).await;
        settle().await;
        reply
    }

    /// Worker `id` reports its conversation and work.
    async fn works(&self, id: &str) {
        let session = self.session(id);
        self.hook(
            session,
            "SessionStart",
            json!({"session_id": format!("conv-{id}")}),
        )
        .await;
        self.hook(session, "UserPromptSubmit", json!({})).await;
    }

    async fn stops(&self, id: &str, answer: &str) -> HookReply {
        let session = self.session(id);
        self.hook(session, "Stop", json!({"last_assistant_message": answer}))
            .await
    }

    async fn exits(&self, id: &str, code: u32) {
        let session = self.session(id);
        lock(&self.terminals.live).remove(&session);
        self.calls.session_ended(session, Some(code), None);
        settle().await;
    }

    /// Runs `other` on a thread of its own while the next `Stop` hook is
    /// inside its adapter, and gives it time to get as far as it can. The
    /// adapter holds nothing after that: the turn is then over.
    fn during_a_stop<T: Send + 'static>(
        &self,
        other: impl Future<Output = T> + Send + 'static,
    ) -> Arc<Mutex<Option<std::thread::JoinHandle<T>>>> {
        let running = Arc::new(Mutex::new(None));
        let started = Arc::clone(&running);
        let adapters = Arc::clone(&self.adapters);
        let runtime = tokio::runtime::Handle::current();
        *lock(&self.adapters.during_stop) = Some(Box::new(move || {
            let (done, finished) = std::sync::mpsc::channel();
            let thread = std::thread::spawn(move || {
                let out = runtime.block_on(other);
                let _ = done.send(());
                out
            });
            // Long enough to finish, when nothing keeps it waiting.
            let _ = finished.recv_timeout(Duration::from_millis(500));
            lock(&adapters.replies).clear();
            *lock(&started) = Some(thread);
        }));
        running
    }

    /// What `other` gave. This thread also drives what `other` waits for, so
    /// it must not block.
    async fn joined<T: Send + 'static>(running: &Mutex<Option<std::thread::JoinHandle<T>>>) -> T {
        let thread = lock(running).take().unwrap();
        let join = tokio::task::spawn_blocking(|| thread.join().unwrap());
        join.await.unwrap()
    }

    /// A headless run prints `output` and exits with no error.
    async fn prints(&self, id: &str, output: &str) {
        let session = self.session(id);
        lock(&self.terminals.live).remove(&session);
        self.calls
            .session_ended(session, Some(0), Some(output.into()));
        settle().await;
    }

    async fn status(&self, caller: SessionId, id: &str) -> (CallState, Option<String>) {
        let rows = self.calls.ls(caller).await.unwrap();
        let row = rows.into_iter().find(|row| row.id == id).unwrap();
        (row.state, row.elapsed)
    }

    async fn ids(&self, caller: SessionId) -> Vec<String> {
        let rows = self.calls.ls(caller).await.unwrap();
        rows.into_iter().map(|row| row.id).collect()
    }

    async fn state(&self, caller: SessionId, id: &str) -> CallState {
        self.status(caller, id).await.0
    }

    fn delivered(&self) -> Vec<(usize, String)> {
        lock(&self.adapters.delivered).clone()
    }

    fn launches(&self) -> Vec<LaunchCtx> {
        lock(&self.adapters.launches).clone()
    }

    fn limits(&self, text: &str) {
        lock(&self.files.contents).insert(LIMITS.into(), text.into());
    }

    /// `session parent conversation` of every stored link.
    async fn links(&self) -> Vec<(String, Option<String>, Option<String>)> {
        self.calls.flush_links().await;
        self.store
            .agent_links()
            .await
            .unwrap()
            .into_iter()
            .map(|link| (link.session, link.parent, link.conversation))
            .collect()
    }

    /// Runs `send` in a task and lets it go as far as it can.
    async fn sending(
        &self,
        caller: SessionId,
        id: &str,
        text: &str,
    ) -> tokio::task::JoinHandle<Result<Sent, CallError>> {
        let calls = self.calls.clone();
        let (id, text) = (id.to_owned(), text.to_owned());
        let handle = tokio::spawn(async move { calls.send(caller, &id, &text).await });
        settle().await;
        handle
    }

    /// A headless worker whose first turn is over and whose second run is
    /// inside its terminal's open.
    async fn opening_again(
        &self,
        caller: SessionId,
    ) -> (String, tokio::task::JoinHandle<Result<Sent, CallError>>) {
        let id = self.headless(caller, "first").await;
        self.works(&id).await;
        self.exits(&id, 0).await;
        self.launcher.open_gate.close();
        let second = self.sending(caller, &id, "second").await;
        self.launcher.open_gate.holds(1).await;
        (id, second)
    }

    /// The text of each run's task, without its sender line.
    fn tasks(&self) -> Vec<String> {
        let tasks = self.launches().into_iter().filter_map(|launch| launch.task);
        tasks
            .map(|task| task.split_once('\n').unwrap().1.to_owned())
            .collect()
    }

    /// Runs `wait` in a task and lets it register.
    async fn waiting(
        &self,
        caller: SessionId,
        id: Option<&str>,
    ) -> tokio::task::JoinHandle<Result<Waited, CallError>> {
        let calls = self.calls.clone();
        let id = id.map(str::to_owned);
        let handle = tokio::spawn(async move { calls.wait(caller, id.as_deref()).await });
        settle().await;
        handle
    }
}

fn changed(waited: Waited) -> Status {
    match waited {
        Waited::Changed(status) => status,
        other => panic!("not a change: {other:?}"),
    }
}

fn report(status: &Status) -> (&'static str, Option<&str>, Option<&str>) {
    let report = status.report.as_ref().expect("a report");
    (
        report.reason,
        report.answer.as_deref(),
        report.detail.as_deref(),
    )
}

#[test]
fn the_intro_is_the_design_text_byte_for_byte() {
    let clis = [
        WorkerCli {
            cli: AgentCli::Codex,
            tui: true,
            headless: true,
        },
        WorkerCli {
            cli: AgentCli::GeminiCli,
            tui: false,
            headless: true,
        },
        WorkerCli {
            cli: AgentCli::Custom,
            tui: true,
            headless: false,
        },
        WorkerCli {
            cli: AgentCli::OpenCode,
            tui: false,
            headless: false,
        },
        WorkerCli {
            cli: AgentCli::ClaudeCode,
            tui: true,
            headless: false,
        },
    ];
    let text = |list: &str| {
        format!(
            "You run inside Tauminus. The shell command `tauminus` opens workers in their own terminals or in headless mode and passes messages between agents.\nInstalled and enabled worker CLIs: {list}.\n`tauminus guide` lists commands, examples and limits.\nA message starting with [tauminus from ID] identifies the sending agent or terminal. The agent that opened you can read your normal answer when you stop.\n"
        )
    };
    assert_eq!(
        intro::intro(&clis),
        text("codex (TUI, --headless), gemini (--headless), claude (TUI)")
    );
    assert_eq!(intro::intro(&[]), text("none"));
    assert_eq!(intro::intro(&[]).len(), 396);
}

#[tokio::test(start_paused = true)]
async fn a_start_returns_an_id_at_once_and_opens_in_the_background() {
    let world = world();
    let shell = world.shell();
    let mut start = request("codex", false, "Review cart.js\nand tests");
    start.args = vec!["--model".into(), String::new()];
    let id = world.calls.start(shell, start).await.unwrap();
    assert_eq!(id, "01010101");
    assert_eq!(
        world.calls.ls(shell).await.unwrap(),
        [Listed {
            id: id.clone(),
            cli: "codex",
            state: CallState::Opening,
            elapsed: Some("0s".into()),
            parent: Some("a0000000".into()),
        }]
    );
    settle().await;
    let launch = world.launches().remove(0);
    assert_eq!(
        launch.task.as_deref(),
        Some("[tauminus from a0000000]\nReview cart.js\nand tests")
    );
    assert_eq!(launch.session, world.session(&id));
    assert_eq!(launch.folder, "/src/shop");
    assert_eq!(launch.program, "/bin/codex");
    assert_eq!(launch.helper, "/bin/tauminus");
    assert_eq!(launch.user_args, ["--model", ""]);
    assert_eq!(
        launch.intro,
        intro::intro(&[both(AgentCli::ClaudeCode), both(AgentCli::Codex)])
    );
    assert!(!launch.headless);
    assert_eq!(launch.resume, None);
    assert_eq!(
        world.links().await,
        [(world.session(&id).hex(), Some(shell.hex()), None)]
    );
}

#[tokio::test(start_paused = true)]
async fn worker_admission_refuses_a_reserved_flag_before_a_slot_or_link() {
    let world = world();
    let shell = world.shell();
    let mut start = request("codex", false, "private task");
    start.args.push("--yolo".into());
    assert_eq!(
        world.calls.start(shell, start).await,
        Err(CallError::Invalid("--yolo".into()))
    );
    assert!(lock(&world.launcher.reserved).is_empty());
    assert!(world.links().await.is_empty());
    assert!(world.calls.ls(shell).await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_start_is_refused_before_anything_opens() {
    let world = world();
    let shell = world.shell();
    *lock(&world.launcher.clis) = vec![WorkerCli {
        cli: AgentCli::Codex,
        tui: true,
        headless: false,
    }];
    let refused = |request| world.calls.start(shell, request);
    for (start, code) in [
        (request("goose", false, "x"), "cli_unavailable"),
        (request("custom", false, "x"), "cli_unavailable"),
        (request("claude", false, "x"), "cli_unavailable"),
        (request("codex", true, "x"), "cli_unavailable"),
        (
            StartRequest {
                worktree: Some(Worktree::Unnamed),
                ..request("codex", false, "x")
            },
            "failed",
        ),
        (
            StartRequest {
                args: vec!["a".into(); 65],
                ..request("codex", false, "x")
            },
            "invalid",
        ),
    ] {
        assert_eq!(refused(start).await.unwrap_err().code(), code);
    }
    assert_eq!(
        world
            .calls
            .start(shell_id(1), request("codex", false, "x"))
            .await,
        Err(CallError::NotInSession)
    );
    assert!(lock(&world.launcher.reserved).is_empty());
    assert!(world.calls.ls(shell).await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_launch_that_fails_ends_the_worker_with_the_cause() {
    for in_adapter in [true, false] {
        let world = world();
        let root = world.root(0).await;
        let cause = Some("no such model".to_owned());
        if in_adapter {
            *lock(&world.adapters.launch_error) = cause;
        } else {
            *lock(&world.launcher.open_error) = cause;
        }
        let id = world.start(root, "x").await;
        assert_eq!(world.state(root, &id).await, CallState::Ended);
        assert_eq!(
            world.delivered(),
            [(0, format!("[tauminus from {id}]\nerror: no such model"))]
        );
    }
}

#[tokio::test(start_paused = true)]
async fn an_interactive_turn_is_timed_answered_and_read() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "Say BLUE").await;
    assert_eq!(world.state(shell, &id).await, CallState::Opening);
    tokio::time::advance(Duration::from_secs(5)).await;
    world.works(&id).await;
    assert_eq!(
        world.status(shell, &id).await,
        (CallState::Working, Some("5s".into()))
    );
    let wait = world.waiting(shell, Some(&id)).await;
    tokio::time::advance(Duration::from_secs(41)).await;
    let session = world.session(&id);
    world.hook(session, "PermissionRequest", json!({})).await;
    let asking = changed(wait.await.unwrap().unwrap());
    assert_eq!(asking.state, CallState::Asking);
    assert_eq!(asking.elapsed.as_deref(), Some("46s"));
    assert_eq!(asking.report, None);

    world.calls.report(session, AgentEvent::Working);
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    world.stops(&id, "BLUE").await;
    let stopped = changed(world.calls.wait(shell, Some(&id)).await.unwrap());
    assert_eq!(stopped.state, CallState::Idle);
    assert_eq!(stopped.elapsed, None);
    assert_eq!(report(&stopped), ("finished", Some("BLUE"), None));
    assert_eq!(
        world.calls.read(shell, &id).await,
        Ok(Read::Answer("BLUE".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn a_long_answer_is_cut_in_the_report_and_whole_in_read() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    let long = "a".repeat(2_100);
    world.stops(&id, &long).await;
    let status = changed(world.calls.wait(shell, Some(&id)).await.unwrap());
    let shown = format!("{}\ntauminus read {id}", "a".repeat(2_000));
    assert_eq!(report(&status).1, Some(shown.as_str()));
    assert_eq!(world.calls.read(shell, &id).await, Ok(Read::Answer(long)));
}

#[tokio::test(start_paused = true)]
async fn a_live_opener_gets_each_result_once() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "Say BLUE").await;
    assert_eq!(
        world.launches()[0].task.as_deref(),
        Some("[tauminus from e0e0e0e0]\nSay BLUE")
    );
    world.works(&id).await;
    world.stops(&id, "BLUE").await;
    // The same stop again is the same turn.
    world.stops(&id, "BLUE").await;
    let message = format!("[tauminus from {id}]\nfinished\nBLUE");
    assert_eq!(world.delivered(), [(0, message)]);
    assert_eq!(world.state(root, "e0e0e0e0").await, CallState::Working);

    // A turn the user typed is reported too.
    let session = world.session(&id);
    world.hook(session, "UserPromptSubmit", json!({})).await;
    world.stops(&id, "GREEN").await;
    assert_eq!(world.delivered().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_wait_of_the_opener_takes_the_result() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "x").await;
    world.works(&id).await;
    let first = world.waiting(root, Some(&id)).await;
    let second = world.waiting(root, None).await;
    world.stops(&id, "BLUE").await;
    for wait in [first, second] {
        let status = changed(wait.await.unwrap().unwrap());
        assert_eq!(status.id, id);
        assert_eq!(report(&status), ("finished", Some("BLUE"), None));
    }
    assert!(world.delivered().is_empty());
    assert_eq!(world.calls.registered_waits(), 0);
}

#[tokio::test(start_paused = true)]
async fn another_agents_wait_does_not_count_as_the_openers() {
    let world = world();
    let root = world.root(0).await;
    let other = world.root(1).await;
    let id = world.start(root, "x").await;
    world.works(&id).await;
    let wait = world.waiting(other, Some(&id)).await;
    world.stops(&id, "BLUE").await;
    assert_eq!(
        report(&changed(wait.await.unwrap().unwrap())).1,
        Some("BLUE")
    );
    let message = format!("[tauminus from {id}]\nfinished\nBLUE");
    assert_eq!(world.delivered(), [(0, message)]);
}

#[tokio::test(start_paused = true)]
async fn a_result_a_dropped_wait_never_read_goes_to_the_opener() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "x").await;
    world.works(&id).await;
    {
        let wait = world.calls.wait(root, Some(&id));
        tokio::pin!(wait);
        tokio::select! {
            biased;
            _ = &mut wait => panic!("nothing stopped yet"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(world.calls.registered_waits(), 1);
        world.stops(&id, "BLUE").await;
        assert!(world.delivered().is_empty(), "the wait holds the result");
    }
    settle().await;
    let message = format!("[tauminus from {id}]\nfinished\nBLUE");
    assert_eq!(world.delivered(), [(0, message)]);
}

#[tokio::test(start_paused = true)]
async fn a_wait_that_times_out_or_loses_its_client_leaves_nothing() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;

    let gone = world.waiting(shell, Some(&id)).await;
    assert_eq!(world.calls.registered_waits(), 1);
    gone.abort();
    settle().await;
    assert_eq!(world.calls.registered_waits(), 0);

    let status = match world.calls.wait(shell, Some(&id)).await.unwrap() {
        Waited::StillRunning(Some(status)) => status,
        other => panic!("{other:?}"),
    };
    assert_eq!(status.state, CallState::Working);
    assert_eq!(status.elapsed.as_deref(), Some("50s"));
    assert_eq!(world.calls.registered_waits(), 0);
    assert_eq!(
        world.calls.wait(shell, None).await,
        Ok(Waited::StillRunning(None))
    );
    assert_eq!(world.calls.registered_waits(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_wait_without_an_id_watches_the_busy_direct_workers() {
    let world = world();
    let shell = world.shell();
    assert_eq!(world.calls.wait(shell, None).await, Ok(Waited::NoneRunning));
    let idle = world.start(shell, "x").await;
    world.works(&idle).await;
    world.stops(&idle, "done").await;
    assert_eq!(world.calls.wait(shell, None).await, Ok(Waited::NoneRunning));

    let child = world.start(shell, "y").await;
    world.works(&child).await;
    let grandchild = world.start(world.session(&child), "z").await;
    let wait = world.waiting(shell, None).await;
    world.works(&grandchild).await;
    world.stops(&grandchild, "deep").await;
    assert!(!wait.is_finished(), "only direct workers");
    let session = world.session(&child);
    world.hook(session, "PermissionRequest", json!({})).await;
    let status = changed(wait.await.unwrap().unwrap());
    assert_eq!((status.id, status.state), (child, CallState::Asking));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_that_races_a_wait_is_never_missed() {
    let world = world();
    let shell = world.shell();
    let id = world
        .calls
        .start(shell, request("codex", false, "x"))
        .await
        .unwrap();
    while lock(&world.launcher.reserved).is_empty() {
        yield_now().await;
    }
    let session = world.session(&id);
    for _ in 0..500 {
        world.calls.report(session, AgentEvent::Working);
        let calls = world.calls.clone();
        let target = id.clone();
        let wait = tokio::spawn(async move { calls.wait(shell, Some(&target)).await });
        let calls = world.calls.clone();
        let stop = tokio::spawn(async move {
            calls.report(session, AgentEvent::Stopped(Reason::Finished, None));
        });
        stop.await.unwrap();
        let waited = tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .expect("the wait missed the stop")
            .unwrap()
            .unwrap();
        assert_eq!(changed(waited).state, CallState::Idle);
    }
}

#[tokio::test(start_paused = true)]
async fn a_worker_that_ends_while_its_start_is_opening_stays_ended() {
    let world = world();
    let root = world.root(0).await;
    world.launcher.open_gate.close();
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    let id = world.start(root, "x").await;
    world.launcher.open_gate.holds(1).await;
    let wait = world.waiting(root, Some(&id)).await;
    world.exits(&id, 1).await;
    let status = changed(wait.await.unwrap().unwrap());
    assert_eq!(status.state, CallState::Ended);
    assert_eq!(report(&status), ("exited", None, Some("1")));
    world.launcher.open_gate.release(1);
    settle().await;
    assert_eq!(world.state(root, &id).await, CallState::Ended);
    assert!(world.delivered().is_empty(), "no task and no second report");
    assert_eq!(
        world.calls.stop(root, &id).await,
        Err(CallError::NotRunning)
    );
}

#[tokio::test(start_paused = true)]
async fn a_stop_waits_for_the_end_to_be_confirmed() {
    let world = world();
    let root = world.root(0).await;
    world.launcher.open_gate.close();
    let id = world.start(root, "x").await;
    assert_eq!(
        world.calls.stop(root, &id).await,
        Err(CallError::NotRunning),
        "the terminal has yet to open"
    );
    world.launcher.open_gate.release(1);
    settle().await;
    world.works(&id).await;
    assert_eq!(world.calls.stop(root, &id).await, Ok(()));
    assert_eq!(*lock(&world.terminals.closed), [world.session(&id)]);
    assert_eq!(world.state(root, &id).await, CallState::Working);
    // A turn the CLI reports as it dies is part of the end.
    world.stops(&id, "late").await;
    world.exits(&id, 0).await;
    assert_eq!(
        world.delivered(),
        [(0, format!("[tauminus from {id}]\nstopped"))]
    );
    assert_eq!(
        world.calls.stop(root, &id).await,
        Err(CallError::NotRunning)
    );
    assert_eq!(
        world.calls.stop(root, "a0000000").await,
        Err(CallError::NotFound)
    );
}

#[tokio::test(start_paused = true)]
async fn an_end_names_what_closed_the_terminal() {
    let world = world();
    let root = world.root(0).await;
    let closed = world.start(root, "x").await;
    let exited = world.start(root, "y").await;
    world.calls.close_requested(world.session(&closed));
    world.exits(&closed, 0).await;
    world.exits(&exited, 3).await;
    assert_eq!(
        world.delivered(),
        [
            (0, format!("[tauminus from {closed}]\nclosed by the user")),
            (0, format!("[tauminus from {exited}]\nexited: 3")),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_task_outside_the_arguments_is_delivered_once_when_the_cli_is_ready() {
    let world = world();
    let shell = world.shell();
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    let id = world.start(shell, "Say BLUE").await;
    assert!(world.delivered().is_empty());
    let session = world.session(&id);
    let reply = world
        .hook(session, "SessionStart", json!({"session_id": "c1"}))
        .await;
    assert_eq!(reply.stdout, world.launches()[0].intro);
    let task = (0, "[tauminus from a0000000]\nSay BLUE".to_owned());
    assert_eq!(world.delivered(), std::slice::from_ref(&task));
    // Compaction starts the session again.
    world
        .hook(session, "SessionStart", json!({"session_id": "c1"}))
        .await;
    assert_eq!(world.delivered(), [task]);
    assert_eq!(world.state(shell, &id).await, CallState::Opening);
}

#[tokio::test(start_paused = true)]
async fn a_first_task_that_cannot_be_delivered_ends_the_worker() {
    let world = world();
    let root = world.root(0).await;
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    lock(&world.adapters.replies).push_back(Err("no inbox".into()));
    let id = world.start(root, "x").await;
    let session = world.session(&id);
    world
        .hook(session, "SessionStart", json!({"session_id": "c1"}))
        .await;
    assert_eq!(*lock(&world.terminals.closed), [session]);
    world.exits(&id, 0).await;
    assert_eq!(
        world.delivered().pop().unwrap(),
        (0, format!("[tauminus from {id}]\nerror: no inbox"))
    );
}

#[tokio::test(start_paused = true)]
async fn an_idle_interactive_worker_works_as_soon_as_a_message_arrives() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    world.stops(&id, "BLUE").await;
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(
        world.calls.send(shell, &id, "Also the tests.").await,
        Ok(Sent::Delivered)
    );
    assert_eq!(
        world.status(shell, &id).await,
        (CallState::Working, Some("0s".into()))
    );
    assert_eq!(
        world.delivered(),
        [(0, "[tauminus from a0000000]\nAlso the tests.".to_owned())]
    );
}

#[tokio::test(start_paused = true)]
async fn a_held_message_goes_with_the_hook_that_ends_the_turn() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).extend([Ok(Delivery::Hold), Ok(Delivery::Hold)]);
    assert_eq!(world.calls.send(shell, &id, "one").await, Ok(Sent::Held));
    assert_eq!(world.calls.send(shell, &id, "two").await, Ok(Sent::Held));
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    // Another hook leaves them.
    let session = world.session(&id);
    world.hook(session, "UserPromptSubmit", json!({})).await;
    let wait = world.waiting(shell, Some(&id)).await;
    let reply = world.stops(&id, "BLUE").await;
    assert_eq!(
        reply.stdout,
        "[tauminus from a0000000]\none\n[tauminus from a0000000]\ntwo"
    );
    assert_eq!(
        report(&changed(wait.await.unwrap().unwrap())).1,
        Some("BLUE")
    );
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    let reply = world.stops(&id, "GREEN").await;
    assert_eq!(reply.stdout, "");
    assert_eq!(world.state(shell, &id).await, CallState::Idle);
}

#[tokio::test(start_paused = true)]
async fn a_message_nothing_can_take_is_refused_and_changes_nothing() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    world.stops(&id, "BLUE").await;
    lock(&world.adapters.replies).push_back(Err("the inbox is gone".into()));
    let error = world.calls.send(shell, &id, "hi").await.unwrap_err();
    assert_eq!(error.code(), "cannot_receive");
    assert_eq!(error.to_string(), "the inbox is gone");
    assert_eq!(world.state(shell, &id).await, CallState::Idle);

    let code = |target: &'static str| world.calls.send(shell, target, "hi");
    let parent = world.start(shell, "y").await;
    assert_eq!(code("a0000000").await.unwrap_err().code(), "cannot_receive");
    assert_eq!(code("99999999").await, Err(CallError::NotFound));
    assert_eq!(
        world.calls.send(shell_id(1), &id, "hi").await,
        Err(CallError::NotInSession)
    );
    world.exits(&parent, 0).await;
    assert_eq!(
        world.calls.send(shell, &parent, "hi").await,
        Err(CallError::NotRunning)
    );
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_ends_during_delivery_is_not_started_again() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    world.stops(&id, "one").await;
    world.adapters.deliver_gate.close();
    let calls = world.calls.clone();
    let target = id.clone();
    let send = tokio::spawn(async move { calls.send(shell, &target, "hi").await });
    world.adapters.deliver_gate.holds(1).await;
    let session = world.session(&id);
    world.hook(session, "UserPromptSubmit", json!({})).await;
    world.stops(&id, "two").await;
    world.adapters.deliver_gate.release(1);
    assert_eq!(send.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(world.state(shell, &id).await, CallState::Idle);
}

#[tokio::test(start_paused = true)]
async fn a_message_to_hold_for_a_turn_that_just_ended_is_delivered_again() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    world.adapters.deliver_gate.close();
    let calls = world.calls.clone();
    let target = id.clone();
    let send = tokio::spawn(async move { calls.send(shell, &target, "hi").await });
    world.adapters.deliver_gate.holds(1).await;
    world.stops(&id, "one").await;
    world.adapters.deliver_gate.release(2);
    assert_eq!(send.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(world.delivered().len(), 2);
    assert_eq!(world.state(shell, &id).await, CallState::Working);
}

#[tokio::test(start_paused = true)]
async fn messages_to_one_agent_arrive_in_the_order_sent() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    world.adapters.deliver_gate.close();
    let mut sends = Vec::new();
    for text in ["one", "two"] {
        let calls = world.calls.clone();
        let target = id.clone();
        sends.push(tokio::spawn(async move {
            calls.send(shell, &target, text).await
        }));
        settle().await;
    }
    // Only the first is in the adapter.
    assert_eq!(
        world.adapters.deliver_gate.arrived.load(Ordering::SeqCst),
        1
    );
    world.adapters.deliver_gate.release(2);
    for send in sends {
        assert_eq!(send.await.unwrap(), Ok(Sent::Delivered));
    }
    let texts: Vec<String> = world
        .delivered()
        .into_iter()
        .map(|(_, text)| text)
        .collect();
    assert_eq!(
        texts,
        [
            "[tauminus from a0000000]\none",
            "[tauminus from a0000000]\ntwo"
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_headless_turn_ends_when_its_process_exits() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    assert!(world.launches()[0].headless);
    world.works(&id).await;
    world.stops(&id, "GOLD").await;
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    let session = world.session(&id);
    world.hook(session, "PermissionRequest", json!({})).await;
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    let wait = world.waiting(shell, Some(&id)).await;
    world.exits(&id, 0).await;
    let status = changed(wait.await.unwrap().unwrap());
    assert_eq!(status.state, CallState::Idle);
    assert_eq!(report(&status), ("finished", Some("GOLD"), None));
}

#[tokio::test(start_paused = true)]
async fn a_headless_turn_takes_its_answer_from_the_output_or_fails_without_one() {
    let world = world();
    let root = world.root(0).await;
    let quiet = world.headless(root, "x").await;
    let session = world.session(&quiet);
    lock(&world.terminals.live).remove(&session);
    world
        .calls
        .session_ended(session, Some(0), Some("printed".into()));
    settle().await;
    let failing = world.headless(root, "y").await;
    world.works(&failing).await;
    world.stops(&failing, "half").await;
    world.exits(&failing, 2).await;
    assert_eq!(
        world.delivered(),
        [
            (0, format!("[tauminus from {quiet}]\nfinished\nprinted")),
            (0, format!("[tauminus from {failing}]\nerror: exit code 2")),
        ]
    );
    assert_eq!(
        world.calls.read(root, &failing).await,
        Err(CallError::NoAnswer)
    );
    assert_eq!(world.state(root, &failing).await, CallState::Idle);
}

#[tokio::test(start_paused = true)]
async fn a_busy_headless_worker_resumes_with_the_held_messages() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    world.works(&id).await;
    let first = world.session(&id);
    let child = world.start(first, "sub").await;
    assert_eq!(world.calls.send(shell, &id, "one").await, Ok(Sent::Held));
    assert_eq!(world.calls.send(shell, &id, "two").await, Ok(Sent::Held));
    assert!(world.delivered().is_empty());
    let wait = world.waiting(shell, Some(&id)).await;
    world.stops(&id, "first answer").await;
    world.exits(&id, 0).await;
    let status = changed(wait.await.unwrap().unwrap());
    assert_eq!(status.state, CallState::Idle, "the wait completes first");
    assert_eq!(report(&status).1, Some("first answer"));

    let second = world.session(&id);
    assert_ne!(first, second);
    let launch = world.launches().pop().unwrap();
    assert_eq!(launch.session, second);
    assert_eq!(
        launch.resume.as_deref(),
        Some(format!("conv-{id}").as_str())
    );
    assert_eq!(
        launch.task.as_deref(),
        Some("[tauminus from a0000000]\none\n[tauminus from a0000000]\ntwo")
    );
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    // The node, its worker's parent and both rows moved.
    let rows = world.calls.ls(shell).await.unwrap();
    assert_eq!(rows[1].parent.as_deref(), Some(id.as_str()));
    assert_eq!(
        world.links().await,
        [
            (world.session(&child).hex(), Some(second.hex()), None),
            (second.hex(), Some(shell.hex()), Some(format!("conv-{id}"))),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_message_to_an_idle_headless_worker_runs_it_again() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    world.works(&id).await;
    world.exits(&id, 0).await;
    let first = world.session(&id);

    world.launcher.open_gate.close();
    let calls = world.calls.clone();
    let target = id.clone();
    let send = tokio::spawn(async move { calls.send(shell, &target, "again").await });
    world.launcher.open_gate.holds(1).await;
    // A second message meets a run that is starting.
    assert_eq!(world.calls.send(shell, &id, "more").await, Ok(Sent::Held));
    world.launcher.open_gate.release(10);
    assert_eq!(send.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    assert_ne!(world.session(&id), first);
    assert_eq!(world.launches().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_message_while_a_run_is_being_built_does_not_start_another() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    world.works(&id).await;
    world.exits(&id, 0).await;

    world.adapters.launch_gate.close();
    let calls = world.calls.clone();
    let target = id.clone();
    let first = tokio::spawn(async move { calls.send(shell, &target, "again").await });
    world.adapters.launch_gate.holds(1).await;
    let calls = world.calls.clone();
    let target = id.clone();
    let second = tokio::spawn(async move { calls.send(shell, &target, "more").await });
    settle().await;
    assert!(second.is_finished(), "it waits for the end of the turn");
    assert_eq!(second.await.unwrap(), Ok(Sent::Held));
    assert_eq!(
        world.calls.stop(shell, &id).await,
        Err(CallError::NotRunning),
        "the run's terminal has yet to open"
    );
    world.adapters.launch_gate.release(1);
    assert_eq!(first.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(world.launches().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_card_closed_while_a_run_that_fails_was_starting_ends_the_worker() {
    let world = world();
    let root = world.root(0).await;
    let id = world.headless(root, "x").await;
    world.works(&id).await;
    world.exits(&id, 0).await;

    world.launcher.open_gate.close();
    *lock(&world.launcher.open_error) = Some("boom".into());
    let calls = world.calls.clone();
    let target = id.clone();
    let send = tokio::spawn(async move { calls.send(root, &target, "again").await });
    world.launcher.open_gate.holds(1).await;
    world.calls.close_requested(world.session(&id));
    world.launcher.open_gate.release(1);
    assert_eq!(send.await.unwrap().unwrap_err().code(), "failed");
    settle().await;
    assert_eq!(world.state(root, &id).await, CallState::Ended);
    assert_eq!(
        world.delivered().pop().unwrap(),
        (0, format!("[tauminus from {id}]\nclosed by the user"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_headless_run_that_exits_before_its_start_returns_is_idle() {
    let world = world();
    let shell = world.shell();
    world.launcher.open_gate.close();
    let id = world.headless(shell, "x").await;
    world.launcher.open_gate.holds(1).await;
    world.exits(&id, 0).await;
    world.launcher.open_gate.release(1);
    settle().await;
    assert_eq!(world.state(shell, &id).await, CallState::Idle);
    assert_eq!(
        world.calls.send(shell, &id, "hi").await.unwrap_err().code(),
        "cannot_receive",
        "no conversation to go on with"
    );
    assert_eq!(world.launches().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_task_sent_after_an_exit_inside_the_terminals_open_runs_once() {
    let world = world();
    let shell = world.shell();
    let (id, second) = world.opening_again(shell).await;
    world.exits(&id, 0).await;
    let third = world.sending(shell, &id, "third").await;
    world.launcher.open_gate.release(10);
    assert_eq!(second.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(third.await.unwrap(), Ok(Sent::Delivered));
    settle().await;
    world.exits(&id, 0).await;
    assert_eq!(world.tasks(), ["first", "second", "third"]);
    assert_eq!(world.state(shell, &id).await, CallState::Idle);
}

#[tokio::test(start_paused = true)]
async fn closing_a_worker_that_exited_inside_the_terminals_open_ends_it() {
    let world = world();
    let shell = world.shell();
    let (id, second) = world.opening_again(shell).await;
    world.exits(&id, 0).await;
    world.calls.close_requested(world.session(&id));
    assert_eq!(world.state(shell, &id).await, CallState::Ended);
    world.launcher.open_gate.release(1);
    assert_eq!(second.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(world.state(shell, &id).await, CallState::Ended);
}

#[tokio::test(start_paused = true)]
async fn a_late_open_leaves_the_newer_session_alone() {
    for fails in [false, true] {
        let world = world();
        let shell = world.shell();
        let (id, second) = world.opening_again(shell).await;
        world.exits(&id, 0).await;
        world.adapters.launch_gate.close();
        let third = world.sending(shell, &id, "third").await;
        world.adapters.launch_gate.holds(1).await;
        let newer = world.session(&id);

        if fails {
            *lock(&world.launcher.open_error) = Some("boom".into());
        }
        world.launcher.open_gate.release(1);
        assert_eq!(second.await.unwrap().is_err(), fails);
        *lock(&world.launcher.open_error) = None;

        // The third run is still the one that is starting.
        let fourth = world.sending(shell, &id, "fourth").await;
        assert!(fourth.is_finished(), "it started another run");
        assert_eq!(fourth.await.unwrap(), Ok(Sent::Held));
        assert_eq!(world.session(&id), newer);
        world.adapters.launch_gate.release(10);
        world.launcher.open_gate.release(10);
        assert_eq!(third.await.unwrap(), Ok(Sent::Delivered));
        settle().await;
        world.exits(&id, 0).await;
        assert_eq!(world.tasks(), ["first", "second", "third", "fourth"]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_open_leaves_the_run_reserved_for_held_messages_alone() {
    // A first and a later run, whose open returns or fails as it exits.
    for (later, fails) in [(false, false), (false, true), (true, false), (true, true)] {
        let world = world();
        let shell = world.shell();
        let (id, second) = if later {
            let (id, second) = world.opening_again(shell).await;
            (id, Some(second))
        } else {
            world.launcher.open_gate.close();
            let id = world.headless(shell, "first").await;
            world.launcher.open_gate.holds(1).await;
            world.works(&id).await;
            (id, None)
        };
        assert_eq!(world.calls.send(shell, &id, "held").await, Ok(Sent::Held));
        world.adapters.launch_gate.close();
        if fails {
            *lock(&world.launcher.open_error) = Some("boom".into());
        }

        // The open returns before the run for the held message has a session.
        world.launcher.open_gate.release(1);
        world.exits(&id, 0).await;
        *lock(&world.launcher.open_error) = None;
        if let Some(second) = second {
            assert_eq!(second.await.unwrap().is_err(), fails);
        }
        assert_eq!(world.state(shell, &id).await, CallState::Idle);
        let next = world.sending(shell, &id, "next").await;
        assert!(next.is_finished(), "it started another run");
        assert_eq!(next.await.unwrap(), Ok(Sent::Held));

        world.adapters.launch_gate.release(10);
        world.launcher.open_gate.release(10);
        settle().await;
        world.exits(&id, 0).await;
        let mut tasks = vec!["first", "held", "next"];
        if later {
            tasks.insert(1, "second");
        }
        assert_eq!(world.tasks(), tasks, "later: {later}, fails: {fails}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_hook_after_a_run_that_did_not_open_changes_nothing() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    world.works(&id).await;
    world.exits(&id, 0).await;
    let first = world.session(&id);
    *lock(&world.launcher.open_error) = Some("boom".into());
    assert!(world.calls.send(shell, &id, "again").await.is_err());
    world.hook(first, "UserPromptSubmit", json!({})).await;
    assert_eq!(world.state(shell, &id).await, CallState::Idle);
}

#[tokio::test(start_paused = true)]
async fn a_run_that_cannot_resume_leaves_the_worker_as_it_was() {
    for (in_adapter, code) in [(true, "cannot_receive"), (false, "failed")] {
        let world = world();
        let shell = world.shell();
        let id = world.headless(shell, "x").await;
        world.works(&id).await;
        world.stops(&id, "GOLD").await;
        world.exits(&id, 0).await;
        let first = world.session(&id);
        let cause = Some("cannot resume".to_owned());
        if in_adapter {
            *lock(&world.adapters.launch_error) = cause;
        } else {
            *lock(&world.launcher.open_error) = cause;
        }
        let error = world.calls.send(shell, &id, "hi").await.unwrap_err();
        assert_eq!(error.code(), code);
        let status = changed(world.calls.wait(shell, Some(&id)).await.unwrap());
        assert_eq!(status.state, CallState::Idle);
        assert_eq!(report(&status).1, Some("GOLD"));
        assert_eq!(
            world.links().await,
            [(first.hex(), Some(shell.hex()), Some(format!("conv-{id}")))]
        );
        *lock(&world.adapters.launch_error) = None;
        *lock(&world.launcher.open_error) = None;
        assert_eq!(
            world.calls.send(shell, &id, "hi").await,
            Ok(Sent::Delivered)
        );
    }
}

#[tokio::test(start_paused = true)]
async fn a_resume_with_no_session_to_reserve_fails_and_can_be_tried_again() {
    let world = world();
    let root = world.root(0).await;
    let id = world.headless(root, "x").await;
    world.works(&id).await;
    assert_eq!(world.calls.send(root, &id, "one").await, Ok(Sent::Held));
    world.launcher.full.store(true, Ordering::SeqCst);
    world.exits(&id, 0).await;
    // The message it had accepted is reported as lost.
    assert_eq!(
        world.delivered().pop().unwrap(),
        (
            0,
            format!("[tauminus from {id}]\nerror: no session can open")
        )
    );
    let error = world.calls.send(root, &id, "two").await.unwrap_err();
    assert_eq!((error.code(), world.launches().len()), ("failed", 1));
    world.launcher.full.store(false, Ordering::SeqCst);
    assert_eq!(
        world.calls.send(root, &id, "three").await,
        Ok(Sent::Delivered)
    );
}

#[tokio::test(start_paused = true)]
async fn held_messages_a_run_cannot_take_are_reported_to_the_opener() {
    let world = world();
    let root = world.root(0).await;
    let id = world.headless(root, "x").await;
    world.works(&id).await;
    assert_eq!(world.calls.send(root, &id, "one").await, Ok(Sent::Held));
    *lock(&world.launcher.open_error) = Some("no resume".into());
    world.exits(&id, 0).await;
    assert_eq!(
        world.delivered(),
        [
            (0, format!("[tauminus from {id}]\nfinished")),
            (0, format!("[tauminus from {id}]\nerror: no resume")),
        ]
    );
    assert_eq!(world.state(root, &id).await, CallState::Idle);
}

#[tokio::test(start_paused = true)]
async fn an_idle_headless_worker_ends_without_a_process() {
    let world = world();
    let root = world.root(0).await;
    let stopped = world.headless(root, "x").await;
    let closed = world.headless(root, "y").await;
    world.exits(&stopped, 0).await;
    world.exits(&closed, 0).await;
    let wait = world.waiting(root, Some(&stopped)).await;
    assert_eq!(report(&changed(wait.await.unwrap().unwrap())).0, "finished");
    assert_eq!(world.calls.stop(root, &stopped).await, Ok(()));
    world.calls.close_requested(world.session(&closed));
    settle().await;
    assert!(lock(&world.terminals.closed).is_empty());
    let ends: Vec<String> = world
        .delivered()
        .split_off(2)
        .into_iter()
        .map(|d| d.1)
        .collect();
    assert_eq!(
        ends,
        [
            format!("[tauminus from {stopped}]\nstopped"),
            format!("[tauminus from {closed}]\nclosed by the user"),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_late_transcript_error_cannot_stop_the_next_turn() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    let session = world.session(&id);
    let events = Arc::clone(&lock(&world.adapters.events)[0]);
    for turn in ["a", "b"] {
        world
            .hook(session, "UserPromptSubmit", json!({"turn": turn}))
            .await;
    }
    let error = |turn: &str| {
        events(
            AgentEvent::Stopped(Reason::Error(turn.into()), None),
            Some(turn),
        );
    };
    error("a");
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    error("b");
    let status = changed(world.calls.wait(shell, Some(&id)).await.unwrap());
    assert_eq!(status.state, CallState::Idle);
    assert_eq!(report(&status), ("error", None, Some("b")));
}

#[tokio::test(start_paused = true)]
async fn an_adapters_own_events_reach_its_node() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    let events = Arc::clone(&lock(&world.adapters.events)[0]);
    events(AgentEvent::Working, None);
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    events(
        AgentEvent::Stopped(Reason::Finished, Some("from a stream".into())),
        None,
    );
    settle().await;
    assert_eq!(
        world.calls.read(shell, &id).await,
        Ok(Read::Answer("from a stream".into()))
    );
}

#[tokio::test(start_paused = true)]
async fn a_hook_of_another_cli_or_session_is_ignored() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    let session = world.session(&id);
    let hook = |event: &str| Hook {
        event: event.into(),
        payload: json!({"session_id": "c1"}),
        env: BTreeMap::new(),
    };
    for (session, cli, event) in [
        (session, "claude", "SessionStart"),
        (shell, "codex", "SessionStart"),
        (session, "codex", "Broken"),
    ] {
        let reply = world.calls.hook(session, cli, &hook(event)).await;
        assert_eq!((reply.stdout.as_str(), reply.event), ("", None));
    }
    assert_eq!(world.state(shell, &id).await, CallState::Opening);
}

#[tokio::test(start_paused = true)]
async fn a_new_agent_without_a_task_is_idle_and_one_that_did_not_start_is_gone() {
    let world = world();
    let root = world.root(0).await;
    assert_eq!(
        world.calls.ls(root).await.unwrap(),
        [Listed {
            id: "e0e0e0e0".into(),
            cli: "claude",
            state: CallState::Idle,
            elapsed: None,
            parent: None,
        }]
    );
    assert_eq!(
        world.links().await,
        [(root.hex(), None, Some("root0".into()))]
    );
    world.calls.unregister(root);
    assert!(world.calls.ls(root).await.unwrap().is_empty());
    assert!(world.links().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn the_tree_is_two_levels_deep_unless_the_file_says_so() {
    let world = world();
    let shell = world.shell();
    let child = world.start(shell, "x").await;
    let grandchild = world.start(world.session(&child), "y").await;
    let deep = world
        .calls
        .start(world.session(&grandchild), request("codex", false, "z"))
        .await
        .unwrap_err();
    assert_eq!(deep.code(), "depth");
    assert_eq!(
        deep.to_string(),
        "This agent is 2 levels deep. The limit is 2."
    );
    // The file is read again, from the root's folder, whatever the caller's.
    world.limits("max_depth: 3\n");
    let mut deeper = request("codex", false, "z");
    deeper.folder = "/elsewhere".into();
    world
        .calls
        .start(world.session(&grandchild), deeper)
        .await
        .unwrap();
    assert_eq!(*lock(&world.files.reads), [LIMITS]);
    world.limits("max_depth: 0\n");
    assert_eq!(
        world
            .calls
            .start(shell, request("codex", false, "z"))
            .await
            .unwrap_err()
            .code(),
        "depth"
    );
}

#[tokio::test(start_paused = true)]
async fn an_opener_has_only_so_many_workers_that_have_not_ended() {
    let world = world();
    let shell = world.shell();
    world.limits("max_children: 1\n");
    let first = world.start(shell, "x").await;
    world.works(&first).await;
    world.stops(&first, "idle still counts").await;
    let start = || world.calls.start(shell, request("codex", false, "y"));
    assert_eq!(start().await.unwrap_err().code(), "children");
    // Its worker has a limit of its own.
    world.start(world.session(&first), "sub").await;
    world.exits(&first, 0).await;
    start().await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn two_starts_at_the_limit_never_both_pass() {
    let world = world();
    let shell = world.shell();
    world.limits("max_children: 1\n");
    world.files.gate.close();
    let starts: Vec<_> = (0..2)
        .map(|_| {
            let calls = world.calls.clone();
            tokio::spawn(async move { calls.start(shell, request("codex", false, "x")).await })
        })
        .collect();
    world.files.gate.holds(2).await;
    world.files.gate.release(2);
    let mut codes = Vec::new();
    for start in starts {
        codes.push(start.await.unwrap().map_or_else(|e| e.code(), |_| "opened"));
    }
    codes.sort_unstable();
    assert_eq!(codes, ["children", "opened"]);
    assert_eq!(world.calls.ls(shell).await.unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_bad_limits_file_is_a_config_error_with_its_place() {
    let world = world();
    let shell = world.shell();
    let refused = || world.calls.start(shell, request("codex", false, "x"));
    world.limits("max_depth: 2\nmax_dept: 1\n");
    let error = refused().await.unwrap_err();
    assert_eq!(error.code(), "config");
    let text = error.to_string();
    assert!(text.starts_with(&format!("{LIMITS}: ")), "{text}");
    assert!(text.contains("line 2"), "{text}");

    world.limits(&format!("# {}", "x".repeat(70_000)));
    assert_eq!(refused().await.unwrap_err().code(), "config");

    world.limits("max_depth: 1\n");
    world.files.denied.store(true, Ordering::SeqCst);
    assert_eq!(refused().await.unwrap_err().code(), "config");
    world.files.denied.store(false, Ordering::SeqCst);

    lock(&world.terminals.live).insert(
        shell,
        CallerTerminal {
            host: HostRef::Local,
            folder: None,
        },
    );
    assert_eq!(refused().await.unwrap_err().code(), "config");
    lock(&world.terminals.live).insert(
        shell,
        CallerTerminal {
            host: HostRef::Local,
            folder: Some("/gone".into()),
        },
    );
    assert_eq!(refused().await.unwrap_err().code(), "config");
    assert!(world.calls.ls(shell).await.unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_server_that_resolves_a_missing_file_still_gives_the_defaults() {
    let world = world();
    let shell = world.shell();
    world.files.resolves_missing.store(true, Ordering::SeqCst);
    world.start(shell, "x").await;
}

#[tokio::test(start_paused = true)]
async fn a_late_hook_of_an_exited_run_is_not_the_next_runs_answer() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    world.works(&id).await;
    let session = world.session(&id);
    world.exits(&id, 0).await;
    world.hook(session, "UserPromptSubmit", json!({})).await;
    assert_eq!(world.state(shell, &id).await, CallState::Idle);
    world.stops(&id, "stale").await;
    assert_eq!(
        world.calls.send(shell, &id, "again").await,
        Ok(Sent::Delivered)
    );
    world.exits(&id, 0).await;
    let status = changed(world.calls.wait(shell, Some(&id)).await.unwrap());
    assert_eq!(report(&status), ("finished", None, None));
}

#[tokio::test(start_paused = true)]
async fn read_shows_the_screen_during_a_turn() {
    let world = world();
    let shell = world.shell();
    world.launcher.open_gate.close();
    lock(&world.launcher.tokens).push_back(LaunchToken::from_bytes([7; 16]));
    let id = world.start(shell, "x").await;
    let session = world.session(&id);
    let screen = |state, elapsed: &str, text: &str| {
        Ok(Read::Screen {
            state,
            elapsed: Some(elapsed.into()),
            screen: text.into(),
        })
    };
    assert_eq!(
        world.calls.read(shell, &id).await,
        screen(CallState::Opening, "0s", ""),
        "there is no terminal yet"
    );
    world.launcher.open_gate.release(1);
    settle().await;
    lock(&world.terminals.screens).insert(session, Ok("$ npm test".into()));
    world.works(&id).await;
    assert_eq!(
        world.calls.read(shell, &id).await,
        screen(CallState::Working, "0s", "$ npm test")
    );
    world.hook(session, "PermissionRequest", json!({})).await;
    assert_eq!(
        world.calls.read(shell, &id).await,
        screen(CallState::Asking, "0s", "$ npm test")
    );
    assert_eq!(
        lock(&world.terminals.screen_reads).split_off(1),
        [(session, false), (session, true)]
    );
    lock(&world.terminals.screens).insert(session, Err("over capacity".into()));
    let error = world.calls.read(shell, &id).await.unwrap_err();
    assert_eq!(
        (error.code(), error.to_string()),
        ("failed", "over capacity".into())
    );
    world.stops(&id, "BLUE").await;
    world.exits(&id, 0).await;
    assert_eq!(
        world.calls.read(shell, &id).await,
        Ok(Read::Answer("BLUE".into())),
        "an ended worker keeps its answer"
    );
    assert_eq!(
        world.calls.read(shell, "a0000000").await,
        Err(CallError::NotFound)
    );
}

#[tokio::test(start_paused = true)]
async fn results_and_links_last_as_long_as_someone_needs_them() {
    let world = world();
    let root = world.root(0).await;
    let child = world.start(root, "x").await;
    world.works(&child).await;
    let child_session = world.session(&child);
    let grandchild = world.start(child_session, "y").await;
    world.works(&grandchild).await;

    world.stops(&child, "BLUE").await;
    world.exits(&child, 0).await;
    assert_eq!(world.ids(root).await, ["e0e0e0e0", &child, &grandchild]);
    assert_eq!(world.links().await.len(), 3, "the chain to the root");
    assert_eq!(
        world.state(root, &grandchild).await,
        CallState::Working,
        "a worker goes on without its opener"
    );

    world.stops(&grandchild, "deep").await;
    world.exits(&grandchild, 0).await;
    // Its opener had ended: nothing of it is kept.
    assert_eq!(world.ids(root).await, ["e0e0e0e0", &child]);
    assert_eq!(
        world.links().await,
        [(root.hex(), None, Some("root0".into()))],
        "the ended chain is pruned"
    );

    world.calls.session_ended(root, Some(0), None);
    lock(&world.terminals.live).remove(&root);
    settle().await;
    let shell = world.shell();
    assert!(world.calls.ls(shell).await.unwrap().is_empty());
    assert!(world.links().await.is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_opener_that_ends_first_takes_the_retained_results_with_it() {
    let world = world();
    let shell = world.shell();
    let kept = world.start(shell, "x").await;
    let parent = world.start(shell, "y").await;
    let child = world.start(world.session(&parent), "z").await;
    world.works(&kept).await;
    world.stops(&kept, "BLUE").await;
    world.exits(&kept, 0).await;
    world.works(&parent).await;
    world.stops(&parent, "GREEN").await;
    world.exits(&parent, 0).await;
    let watcher = world.root(0).await;
    assert_eq!(
        world.calls.read(watcher, &kept).await,
        Ok(Read::Answer("BLUE".into()))
    );
    lock(&world.terminals.live).remove(&shell);
    world.calls.session_ended(shell, Some(0), None);
    settle().await;
    assert_eq!(
        world.calls.read(watcher, &kept).await,
        Err(CallError::NotFound)
    );
    // Still needed for its worker's place in the tree, but holds no result.
    assert_eq!(
        world.calls.read(watcher, &parent).await,
        Err(CallError::NotFound)
    );
    let rows = world.calls.ls(watcher).await.unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].id, child);
    assert_eq!(rows[0].parent.as_deref(), Some(parent.as_str()));
}

#[tokio::test(start_paused = true)]
async fn ids_are_long_only_where_two_start_the_same() {
    let world = world();
    let shell = world.shell();
    let mut twin = [0x42; 16];
    lock(&world.launcher.tokens).push_back(LaunchToken::from_bytes(twin));
    twin[15] = 0;
    lock(&world.launcher.tokens).push_back(LaunchToken::from_bytes(twin));
    assert_eq!(world.start(shell, "x").await, "42424242");
    let second = world.start(shell, "y").await;
    assert_eq!(second, "42424242424242424242424242424200");
    let ids: Vec<String> = world
        .calls
        .ls(shell)
        .await
        .unwrap()
        .into_iter()
        .map(|row| row.id)
        .collect();
    assert_eq!(ids, ["42424242424242424242424242424242", second.as_str()]);
    assert_eq!(
        world.calls.read(shell, "42424242").await,
        Err(CallError::Ambiguous)
    );
}

#[tokio::test(start_paused = true)]
async fn a_task_names_its_sender_with_the_new_worker_among_the_ids() {
    let world = world();
    let root = world.root(0).await;
    let mut twin = [0xe0; 16];
    twin[15] = 0;
    lock(&world.launcher.tokens).push_back(LaunchToken::from_bytes(twin));
    let child = world.start(root, "x").await;
    let sender = "e0".repeat(16);
    assert_eq!(
        world.launches()[0].task,
        Some(format!("[tauminus from {sender}]\nx"))
    );

    world.works(&child).await;
    let session = world.session(&child);
    assert_eq!(
        world.calls.send(session, &sender, "done").await,
        Ok(Sent::Delivered)
    );
    assert_eq!(
        world.delivered().pop().unwrap(),
        (0, format!("[tauminus from {child}]\ndone"))
    );
}

#[tokio::test(start_paused = true)]
async fn a_plain_caller_shares_collision_checks_between_ls_and_wait() {
    let world = world();
    let root = world.root(0).await;
    let plain = SessionId::new(u128::from(0xe0e0_e0e0_u32) << 96);
    world.terminals.run(plain);
    let full = "e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0e0";

    let rows = world.calls.ls(plain).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].id, full);
    assert_eq!(
        world.calls.wait(plain, Some("e0e0e0e0")).await,
        Err(CallError::Ambiguous)
    );
    let status = changed(world.calls.wait(plain, Some(&rows[0].id)).await.unwrap());
    assert_eq!((status.id.as_str(), status.state), (full, CallState::Idle));

    world.hook(root, "UserPromptSubmit", json!({})).await;
    let wait = world.waiting(plain, Some(&rows[0].id)).await;
    world
        .hook(root, "Stop", json!({"last_assistant_message": "ok"}))
        .await;
    let status = changed(wait.await.unwrap().unwrap());
    assert_eq!((status.id.as_str(), status.state), (full, CallState::Idle));
}

#[tokio::test(start_paused = true)]
async fn a_pruned_caller_is_refused_and_never_becomes_depth_zero() {
    let world = world();
    world.limits("max_depth: 1\n");
    let root = world.root(0).await;
    let child = world.start(root, "x").await;
    let child_session = world.session(&child);
    assert_eq!(world.launches().len(), 1);

    world.files.gate.close();
    let calls = world.calls.clone();
    let start = tokio::spawn(async move {
        calls
            .start(child_session, request("codex", false, "y"))
            .await
    });
    world.files.gate.holds(1).await;
    world.exits(&child, 0).await;
    lock(&world.terminals.live).remove(&root);
    world.calls.session_ended(root, Some(0), None);
    settle().await;
    world.files.gate.release(1);

    assert_eq!(start.await.unwrap(), Err(CallError::NotInSession));
    settle().await;
    assert_eq!(world.launches().len(), 1);

    // A plain shell that never had a row can still start a worker.
    let shell = world.shell();
    world.files.gate.release(1);
    let from_shell = world.start(shell, "from shell").await;
    assert_eq!(world.launches().len(), 2);
    assert_eq!(world.state(shell, &from_shell).await, CallState::Opening);
}

#[tokio::test(start_paused = true)]
async fn a_held_message_without_a_conversation_reports_an_error_and_does_not_relaunch() {
    let world = world();
    let root = world.root(0).await;
    let id = world.headless(root, "x").await;
    assert_eq!(
        world.calls.send(root, &id, "follow up").await,
        Ok(Sent::Held)
    );
    world.exits(&id, 1).await;

    assert_eq!(world.launches().len(), 1);
    assert_eq!(world.state(root, &id).await, CallState::Idle);
    assert_eq!(
        world.delivered(),
        [
            (0, format!("[tauminus from {id}]\nerror: exit code 1")),
            (0, format!("[tauminus from {id}]\nerror: {NO_CONVERSATION}")),
        ]
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_idle_send_does_not_leave_a_headless_worker_stuck_resuming() {
    for fail_launch in [false, true] {
        let world = world();
        let shell = world.shell();
        let id = world.headless(shell, "x").await;
        world.works(&id).await;
        world.exits(&id, 0).await;

        world.adapters.launch_gate.close();
        if fail_launch {
            *lock(&world.adapters.launch_error) = Some("boom".into());
        }
        let calls = world.calls.clone();
        let target = id.clone();
        let send = tokio::spawn(async move { calls.send(shell, &target, "first").await });
        world.adapters.launch_gate.holds(1).await;
        send.abort();
        settle().await;
        world.adapters.launch_gate.release(10);
        settle().await;

        if fail_launch {
            assert_eq!(world.state(shell, &id).await, CallState::Idle);
            *lock(&world.adapters.launch_error) = None;
        } else {
            assert_eq!(world.launches().len(), 2);
            assert_eq!(world.state(shell, &id).await, CallState::Working);
            world.exits(&id, 0).await;
        }

        assert_eq!(
            world.calls.send(shell, &id, "retry").await,
            Ok(Sent::Delivered)
        );
        world.exits(&id, 0).await;
        assert_eq!(world.calls.stop(shell, &id).await, Ok(()));
        assert_eq!(world.state(shell, &id).await, CallState::Ended);
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_headless_resume_wakes_waits_without_repeating_the_last_report() {
    let world = world();
    let root = world.root(0).await;
    let id = world.headless(root, "x").await;
    world.works(&id).await;
    world.stops(&id, "GOLD").await;
    world.exits(&id, 0).await;
    let first_report = (0, format!("[tauminus from {id}]\nfinished\nGOLD"));
    assert_eq!(world.delivered(), std::slice::from_ref(&first_report));

    world.launcher.open_gate.close();
    *lock(&world.launcher.open_error) = Some("boom".into());
    let calls = world.calls.clone();
    let target = id.clone();
    let send = tokio::spawn(async move { calls.send(root, &target, "again").await });
    world.launcher.open_gate.holds(1).await;

    let named = world.waiting(root, Some(&id)).await;
    let direct = world.waiting(root, None).await;
    assert!(!named.is_finished());
    assert!(!direct.is_finished());

    world.launcher.open_gate.release(1);
    assert_eq!(send.await.unwrap().unwrap_err().code(), "failed");
    settle().await;
    assert!(named.is_finished());
    assert!(direct.is_finished());
    for wait in [named, direct] {
        let status = changed(wait.await.unwrap().unwrap());
        assert_eq!(status.id, id);
        assert_eq!(status.state, CallState::Idle);
        assert_eq!(report(&status), ("finished", Some("GOLD"), None));
    }
    assert_eq!(world.calls.registered_waits(), 0);
    assert_eq!(world.delivered(), [first_report]);
}

#[tokio::test(start_paused = true)]
async fn no_content_reaches_the_store_or_a_debug_form() {
    let world = world();
    let root = world.root(0).await;
    let id = world.headless(root, "SECRET-TASK").await;
    world.works(&id).await;
    world.calls.send(root, &id, "SECRET-MESSAGE").await.unwrap();
    world.stops(&id, "SECRET-ANSWER").await;
    world.exits(&id, 0).await;
    assert!(!format!("{:?}", world.links().await).contains("SECRET"));
    assert!(world.store.settings().await.unwrap().is_empty());

    lock(&world.adapters.replies).push_back(Err("SECRET-CAUSE".into()));
    let worker = world.start(root, "x").await;
    world.works(&worker).await;
    let error = world.calls.send(root, &worker, "hi").await.unwrap_err();
    let printed = [
        format!("{error:?}"),
        format!("{:?}", world.launches()),
        format!("{:?}", world.calls.wait(root, Some(&id)).await),
        format!("{:?}", world.calls.read(root, &id).await),
        format!("{:?}", request("codex", false, "SECRET-TASK")),
    ];
    for text in printed {
        assert!(!text.contains("SECRET"), "{text}");
    }
}

#[tokio::test(start_paused = true)]
async fn an_earlier_runs_late_delivery_leaves_the_next_run_alone() {
    for outcome in [Err("no channel".to_owned()), Ok(Delivery::Hold)] {
        let world = world();
        let shell = world.shell();
        world
            .adapters
            .task_not_in_args
            .store(true, Ordering::SeqCst);
        world.adapters.deliver_gate.close();
        lock(&world.adapters.replies).push_back(outcome.clone());
        let id = world.headless(shell, "first").await;
        world.works(&id).await;
        world.adapters.deliver_gate.holds(1).await;
        world.exits(&id, 0).await;
        world
            .adapters
            .task_not_in_args
            .store(false, Ordering::SeqCst);
        let sent = world.calls.send(shell, &id, "second").await;
        assert_eq!(sent, Ok(Sent::Delivered));
        settle().await;
        world.adapters.deliver_gate.release(1);
        settle().await;
        assert!(lock(&world.terminals.closed).is_empty(), "{outcome:?}");
        assert_eq!(world.state(shell, &id).await, CallState::Working);
        world.prints(&id, "SECOND").await;
        let read = world.calls.read(shell, &id).await;
        assert_eq!(read, Ok(Read::Answer("SECOND".into())), "{outcome:?}");
        assert_eq!(world.launches().len(), 2, "{outcome:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_late_callback_of_an_earlier_run_is_not_the_next_runs_answer() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "first").await;
    world.works(&id).await;
    let first = Arc::clone(&lock(&world.adapters.events)[0]);
    world.exits(&id, 0).await;
    let sent = world.calls.send(shell, &id, "second").await;
    assert_eq!(sent, Ok(Sent::Delivered));
    settle().await;
    first(
        AgentEvent::Stopped(Reason::Finished, Some("FIRST".into())),
        None,
    );
    world.prints(&id, "SECOND").await;
    let read = world.calls.read(shell, &id).await;
    assert_eq!(read, Ok(Read::Answer("SECOND".into())));
}

#[tokio::test(start_paused = true)]
async fn a_conversation_named_after_the_exit_is_ignored() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "first").await;
    world.works(&id).await;
    let conversation = format!("conv-{id}");
    let session = world.session(&id);
    let events = Arc::clone(&lock(&world.adapters.events)[0]);
    world.exits(&id, 0).await;
    world
        .hook(session, "SessionStart", json!({"session_id": "other"}))
        .await;
    events(AgentEvent::Started("another".into()), None);
    settle().await;
    assert_eq!(world.links().await[0].2, Some(conversation.clone()));
    let sent = world.calls.send(shell, &id, "second").await;
    assert_eq!(sent, Ok(Sent::Delivered));
    settle().await;
    assert_eq!(world.launches()[1].resume, Some(conversation));
}

#[tokio::test(start_paused = true)]
async fn a_message_sent_while_the_stop_hook_runs_is_not_left_behind() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    let (calls, to) = (world.calls.clone(), id.clone());
    let running = world.during_a_stop(async move { calls.send(shell, &to, "more").await });
    let reply = world.stops(&id, "done").await;
    let sent = World::joined(&running).await;
    settle().await;
    let delivered = world.delivered().iter().any(|(_, t)| t.ends_with("more"));
    match sent {
        Ok(Sent::Held) => assert!(reply.stdout.ends_with("more"), "left in the queue"),
        Ok(Sent::Delivered) => assert!(delivered && reply.stdout.is_empty()),
        Err(error) => panic!("{error:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn two_stop_hooks_at_once_deliver_a_held_message_once() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(shell, &id, "more").await, Ok(Sent::Held));
    let (calls, session) = (world.calls.clone(), world.session(&id));
    let running = world.during_a_stop(async move {
        let hook = Hook {
            event: "Stop".into(),
            payload: json!({}),
            env: BTreeMap::new(),
        };
        calls.hook(session, "codex", &hook).await
    });
    let first = world.stops(&id, "done").await;
    let second = World::joined(&running).await;
    assert_eq!(first.stdout, "[tauminus from a0000000]\nmore");
    assert_eq!(second.stdout, "");
}

#[tokio::test(start_paused = true)]
async fn a_message_to_hold_for_a_turn_already_reported_stopped_is_offered_again() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    let stopped = AgentEvent::Stopped(Reason::Finished, None);
    world.calls.report(world.session(&id), stopped);
    world.adapters.deliver_gate.close();
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    let sent = world.sending(shell, &id, "more").await;
    world.adapters.deliver_gate.holds(1).await;
    // Its hook comes after, and finds nothing to take.
    assert_eq!(world.stops(&id, "done").await.stdout, "");
    world.adapters.deliver_gate.release(2);
    assert_eq!(sent.await.unwrap(), Ok(Sent::Delivered));
}

/// The reply line a hook's `stdout` goes out in.
fn reply_line(stdout: &str) -> usize {
    json!({"stdout": stdout, "v": 1}).to_string().len() + 1
}

#[tokio::test(start_paused = true)]
async fn held_messages_over_one_reply_line_go_out_in_turn_and_in_order() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    // Each is held within the limit, and escaping makes the three together
    // too long for one reply line.
    let texts = ["1", "2", "3"].map(|n| format!("{n}{}", "\"".repeat(200_000)));
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    for text in &texts {
        assert_eq!(world.calls.send(shell, &id, text).await, Ok(Sent::Held));
    }
    let line = |text: &str| format!("[tauminus from a0000000]\n{text}");
    let reply = world.stops(&id, "one").await;
    assert_eq!(reply.stdout, [line(&texts[0]), line(&texts[1])].join("\n"));
    assert!(reply_line(&reply.stdout) <= MAX_LINE);
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    // A new one stays behind what was left, though the adapter could take it.
    assert_eq!(world.calls.send(shell, &id, "c").await, Ok(Sent::Held));
    let reply = world.stops(&id, "two").await;
    assert_eq!(reply.stdout, [line(&texts[2]), line("c")].join("\n"));
    assert_eq!(world.stops(&id, "three").await.stdout, "");
    // The others queued behind the first, which alone was offered.
    assert_eq!(world.delivered().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_message_no_reply_line_can_carry_is_refused() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    // Escaped once it fits a request, escaped twice no reply.
    let text = "\n".repeat(400_000);
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    let refused = world.calls.send(shell, &id, &text).await.unwrap_err();
    assert_eq!(refused.code(), "too_large");
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    assert_eq!(world.stops(&id, "done").await.stdout, "");
}

#[tokio::test(start_paused = true)]
async fn an_empty_hook_answer_leaves_a_headless_turn_its_output() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    world.works(&id).await;
    world.stops(&id, "").await;
    world.prints(&id, "PRINTED").await;
    let read = world.calls.read(shell, &id).await;
    assert_eq!(read, Ok(Read::Answer("PRINTED".into())));
    // One with text still comes before the output.
    let sent = world.calls.send(shell, &id, "again").await;
    assert_eq!(sent, Ok(Sent::Delivered));
    settle().await;
    world.stops(&id, "HOOKED").await;
    world.prints(&id, "PRINTED").await;
    let read = world.calls.read(shell, &id).await;
    assert_eq!(read, Ok(Read::Answer("HOOKED".into())));
}

#[tokio::test(start_paused = true)]
async fn a_wait_for_an_agent_that_did_not_start_ends_at_once_with_the_failure() {
    let world = world();
    let shell = world.shell();
    let session = shell_id(0x20);
    let agent = NewAgent {
        session,
        token: LaunchToken::from_bytes([0xe5; 16]),
        cli: AgentCli::ClaudeCode,
        host: HostRef::Local,
        folder: Some("/src/shop".into()),
    };
    world
        .calls
        .register(agent, |events| Ok(world.adapters.adapter(events)))
        .await
        .unwrap();
    let waiting = world.waiting(shell, Some("e5e5e5e5")).await;
    world.calls.unregister(session);
    settle().await;
    assert!(waiting.is_finished());
    let status = changed(waiting.await.unwrap().unwrap());
    let failed = (status.state, report(&status).0);
    assert_eq!(failed, (CallState::Ended, "error"));
    assert_eq!(world.ids(shell).await, Vec::<String>::new());
    assert_eq!(world.links().await, []);
}

#[tokio::test(start_paused = true)]
async fn a_reply_to_a_shell_that_only_sent_says_it_cannot_receive() {
    let world = world();
    let root = world.root(0).await;
    let shell = world.shell();
    let sent = world.calls.send(shell, "e0e0e0e0", "hi").await;
    assert_eq!(sent, Ok(Sent::Delivered));
    let reply = world.calls.send(root, "a0000000", "hello").await;
    assert_eq!(reply.unwrap_err().code(), "cannot_receive");
    // It is no agent, and once it is over its ID is nobody's.
    assert_eq!(world.ids(root).await, ["e0e0e0e0"]);
    lock(&world.terminals.live).remove(&shell);
    world.calls.session_ended(shell, Some(0), None);
    let reply = world.calls.send(root, "a0000000", "hello").await;
    assert_eq!(reply.unwrap_err().code(), "not_found");
}

#[tokio::test(start_paused = true)]
async fn a_limits_file_of_another_shape_or_type_launches_nothing() {
    for text in ["null\n", "max_depth: !!str 2\n", "max_children: !!str 3\n"] {
        let world = world();
        let shell = world.shell();
        world.limits(text);
        let start = request("codex", false, "x");
        let error = world.calls.start(shell, start).await.expect_err(text);
        assert_eq!(error.code(), "config", "{text:?}");
        assert!(error.to_string().contains(LIMITS), "{error}");
        settle().await;
        assert_eq!(world.launches().len(), 0, "{text:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_first_task_no_reply_line_can_carry_ends_the_worker() {
    let world = world();
    let shell = world.shell();
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    let id = world.start(shell, &"\n".repeat(400_000)).await;
    world.works(&id).await;
    assert_eq!(*lock(&world.terminals.closed), [world.session(&id)]);
    world.exits(&id, 1).await;
    let status = changed(world.calls.wait(shell, Some(&id)).await.unwrap());
    assert_eq!(report(&status).0, "error");
}

#[tokio::test(start_paused = true)]
async fn a_first_task_failure_that_comes_after_its_run_exited_leaves_the_worker() {
    let world = world();
    let shell = world.shell();
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    world.adapters.deliver_gate.close();
    lock(&world.adapters.replies).push_back(Err("no channel".to_owned()));
    let id = world.headless(shell, "first").await;
    world.works(&id).await;
    world.adapters.deliver_gate.holds(1).await;
    world.prints(&id, "FIRST").await;
    world.adapters.deliver_gate.release(1);
    settle().await;
    assert!(lock(&world.terminals.closed).is_empty());
    assert_eq!(world.state(shell, &id).await, CallState::Idle);
    let sent = world.sending(shell, &id, "second").await;
    world.works(&id).await;
    world.adapters.deliver_gate.holds(2).await;
    world.adapters.deliver_gate.release(1);
    assert_eq!(sent.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(texts(&world), ["first", "second"]);
}

#[tokio::test(start_paused = true)]
async fn a_message_held_through_an_esc_goes_before_the_next_one() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(shell, &id, "one").await, Ok(Sent::Held));
    let session = world.session(&id);
    world.hook(session, "Interrupt", json!({})).await;
    assert_eq!(world.state(shell, &id).await, CallState::Idle);
    // A delivery that fails keeps what was held, in its place.
    lock(&world.adapters.replies).push_back(Err("the inbox is gone".into()));
    let refused = world.calls.send(shell, &id, "two").await.unwrap_err();
    assert_eq!(refused.code(), "cannot_receive");
    assert_eq!(
        world.calls.send(shell, &id, "three").await,
        Ok(Sent::Delivered)
    );
    let line = |text: &str| format!("[tauminus from a0000000]\n{text}");
    let texts: Vec<String> = world.delivered().into_iter().map(|(_, t)| t).collect();
    // Each goes as it was accepted, in its own delivery.
    assert_eq!(texts[texts.len() - 2..], [line("one"), line("three")]);
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    assert_eq!(world.stops(&id, "done").await.stdout, "");
}

#[tokio::test(start_paused = true)]
async fn texts_an_esc_left_go_out_one_by_one_however_long_together() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    // Each fits alone; joined they would be more than any one delivery.
    let texts = ["1", "2"].map(|n| format!("{n}{}", "\"".repeat(250_000)));
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    for text in &texts {
        assert_eq!(world.calls.send(shell, &id, text).await, Ok(Sent::Held));
    }
    let session = world.session(&id);
    world.hook(session, "Interrupt", json!({})).await;
    // The second is offered once the turn the first started holds it.
    lock(&world.adapters.replies).extend([Ok(Delivery::Delivered), Ok(Delivery::Hold)]);
    assert_eq!(world.calls.send(shell, &id, "c").await, Ok(Sent::Held));
    let line = |text: &str| format!("[tauminus from a0000000]\n{text}");
    let texts_out: Vec<String> = world.delivered().into_iter().map(|(_, t)| t).collect();
    assert_eq!(texts_out[1..], [line(&texts[0]), line(&texts[1])]);
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    let reply = world.stops(&id, "done").await;
    assert_eq!(reply.stdout, [line(&texts[1]), line("c")].join("\n"));
}

#[tokio::test(start_paused = true)]
async fn a_busy_worker_holds_so_many_messages_and_refuses_more_with_the_reason() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    for n in 0..HELD_MESSAGES {
        let sent = world.calls.send(shell, &id, &n.to_string()).await;
        assert_eq!(sent, Ok(Sent::Held), "{n}");
    }
    let refused = world.calls.send(shell, &id, "more").await.unwrap_err();
    assert_eq!(refused.code(), "too_large");
    assert!(refused.to_string().contains("64 messages"), "{refused}");
    let reply = world.stops(&id, "done").await;
    let all: Vec<String> = (0..HELD_MESSAGES)
        .map(|n| format!("[tauminus from a0000000]\n{n}"))
        .collect();
    assert_eq!(reply.stdout, all.join("\n"));

    // Two that are 1 MiB together: the second is refused, the first goes.
    let world = self::world();
    let shell = world.shell();
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    let (first, second) = ("a".repeat(550_091), "b".repeat(550_091));
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(shell, &id, &first).await, Ok(Sent::Held));
    let refused = world.calls.send(shell, &id, &second).await.unwrap_err();
    assert_eq!(refused.code(), "too_large");
    let reply = world.stops(&id, "done").await;
    assert_eq!(reply.stdout, format!("[tauminus from a0000000]\n{first}"));
}

#[tokio::test(start_paused = true)]
async fn a_busy_headless_worker_holds_so_much_and_refuses_more() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "first").await;
    world.works(&id).await;
    let (first, second) = ("a".repeat(600_000), "b".repeat(600_000));
    assert_eq!(world.calls.send(shell, &id, &first).await, Ok(Sent::Held));
    let refused = world.calls.send(shell, &id, &second).await.unwrap_err();
    assert_eq!(refused.code(), "too_large");
    world.exits(&id, 0).await;
    assert_eq!(world.tasks()[1..], [first]);
}

#[tokio::test(start_paused = true)]
async fn a_first_task_held_after_its_turn_ended_is_offered_again() {
    let world = world();
    let shell = world.shell();
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    world.adapters.deliver_gate.close();
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    let id = world.start(shell, "Say BLUE").await;
    world.works(&id).await;
    world.adapters.deliver_gate.holds(1).await;
    // A turn the user typed ends before the delivery of the task answers.
    assert_eq!(world.stops(&id, "typed").await.stdout, "");
    world.adapters.deliver_gate.release(2);
    settle().await;
    let task = "[tauminus from a0000000]\nSay BLUE";
    let offered = world.delivered().into_iter().filter(|(_, t)| t == task);
    assert_eq!(offered.count(), 2);
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    assert_eq!(world.stops(&id, "BLUE").await.stdout, "");
}

#[tokio::test(start_paused = true)]
async fn a_first_task_answered_before_its_delivery_returns_stays_answered() {
    let world = world();
    let shell = world.shell();
    let not_in_args = &world.adapters.task_not_in_args;
    not_in_args.store(true, Ordering::SeqCst);
    world.adapters.deliver_gate.close();
    let id = world.start(shell, "Say BLUE").await;
    world.works(&id).await;
    world.adapters.deliver_gate.holds(1).await;
    world.stops(&id, "BLUE").await;
    world.adapters.deliver_gate.release(1);
    settle().await;
    let status = changed(world.calls.wait(shell, Some(&id)).await.unwrap());
    assert_eq!(status.state, CallState::Idle);
    assert_eq!(report(&status), ("finished", Some("BLUE"), None));
}

/// The `Stop` hook of worker `id` for the turn `turn`.
async fn stops_turn(world: &World, id: &str, turn: &str, answer: &str) -> String {
    let payload = json!({"turn": turn, "last_assistant_message": answer});
    world.hook(world.session(id), "Stop", payload).await.stdout
}

#[tokio::test(start_paused = true)]
async fn a_repeated_stop_does_not_end_the_turn_its_held_text_started() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(root, &id, "more").await, Ok(Sent::Held));
    let more = "[tauminus from e0e0e0e0]\nmore";
    assert_eq!(stops_turn(&world, &id, "t1", "BLUE").await, more);
    assert_eq!(stops_turn(&world, &id, "t1", "BLUE").await, "");
    assert_eq!(world.state(root, &id).await, CallState::Working);
    let reports = || {
        let texts = world.delivered().into_iter().map(|(_, text)| text);
        let results = texts.filter(|text| text.contains("\nfinished\n"));
        let answers: Vec<_> = results
            .map(|text| text.rsplit('\n').next().unwrap().to_owned())
            .collect();
        answers
    };
    assert_eq!(reports(), ["BLUE"]);
    stops_turn(&world, &id, "t2", "GREEN").await;
    assert_eq!(reports(), ["BLUE", "GREEN"]);
    // A message starts a turn before the hook of the last one runs again.
    let sent = world.calls.send(root, &id, "again").await;
    assert_eq!(sent, Ok(Sent::Delivered));
    stops_turn(&world, &id, "t2", "GREEN").await;
    assert_eq!(world.state(root, &id).await, CallState::Working);
    // Another turn may well give the same answer.
    stops_turn(&world, &id, "t3", "GREEN").await;
    assert_eq!(reports(), ["BLUE", "GREEN", "GREEN"]);
    assert_eq!(world.state(root, &id).await, CallState::Idle);
}

/// The results the agent openers were told, by their last line.
fn results(world: &World) -> Vec<String> {
    let texts = world.delivered().into_iter().map(|(_, text)| text);
    texts
        .filter(|text| text.contains("\nfinished\n"))
        .map(|text| text.rsplit('\n').next().unwrap().to_owned())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn hooks_of_every_earlier_turn_leave_the_newer_one_alone() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "x").await;
    world.works(&id).await;
    let session = world.session(&id);
    stops_turn(&world, &id, "t1", "BLUE").await;
    for (turn, answer) in [("t2", "GREEN"), ("t3", "RED")] {
        let sent = world.calls.send(root, &id, "again").await;
        assert_eq!(sent, Ok(Sent::Delivered));
        let earlier = if turn == "t2" {
            &["t1"][..]
        } else {
            &["t1", "t2"]
        };
        for old in earlier {
            assert_eq!(stops_turn(&world, &id, old, "OLD").await, "");
            world
                .hook(session, "PermissionRequest", json!({"turn": old}))
                .await;
            assert_eq!(world.state(root, &id).await, CallState::Working, "{old}");
        }
        stops_turn(&world, &id, turn, answer).await;
    }
    // Nor do they change an idle worker.
    for old in ["t1", "t2", "t3"] {
        stops_turn(&world, &id, old, "OLD").await;
        world
            .hook(session, "UserPromptSubmit", json!({"turn": old}))
            .await;
        assert_eq!(world.state(root, &id).await, CallState::Idle, "{old}");
    }
    assert_eq!(results(&world), ["BLUE", "GREEN", "RED"]);
    let read = world.calls.read(root, &id).await;
    assert_eq!(read, Ok(Read::Answer("RED".into())));
}

#[tokio::test(start_paused = true)]
async fn a_turn_whose_start_comes_late_is_reported_once() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "x").await;
    world.works(&id).await;
    let session = world.session(&id);
    stops_turn(&world, &id, "t1", "BLUE").await;
    stops_turn(&world, &id, "t2", "GREEN").await;
    world
        .hook(session, "UserPromptSubmit", json!({"turn": "t2"}))
        .await;
    assert_eq!(world.state(root, &id).await, CallState::Idle);
    assert_eq!(results(&world), ["BLUE", "GREEN"]);
    // Esc with no turn to end is no stop.
    world
        .hook(session, "Interrupt", json!({"turn": "t3"}))
        .await;
    let read = world.calls.read(root, &id).await;
    assert_eq!(read, Ok(Read::Answer("GREEN".into())));
    // The same between a message and the word that it arrived.
    world.adapters.deliver_gate.close();
    let sending = world.sending(root, &id, "again").await;
    world.adapters.deliver_gate.holds(1).await;
    stops_turn(&world, &id, "t4", "RED").await;
    world.adapters.deliver_gate.release(2);
    assert_eq!(sending.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(world.state(root, &id).await, CallState::Idle);
    let read = world.calls.read(root, &id).await;
    assert_eq!(read, Ok(Read::Answer("RED".into())));
}

#[tokio::test(start_paused = true)]
async fn a_headless_run_takes_no_repeated_stop_and_may_number_its_turns_anew() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    world.works(&id).await;
    let first = world.session(&id);
    stops_turn(&world, &id, "t1", "BLUE").await;
    stops_turn(&world, &id, "t2", "GREEN").await;
    stops_turn(&world, &id, "t1", "BLUE").await;
    world.exits(&id, 0).await;
    let read = world.calls.read(shell, &id).await;
    assert_eq!(read, Ok(Read::Answer("GREEN".into())));
    let sent = world.calls.send(shell, &id, "again").await;
    assert_eq!(sent, Ok(Sent::Delivered));
    world.works(&id).await;
    stops_turn(&world, &id, "t1", "RED").await;
    let late = json!({"turn": "t2", "last_assistant_message": "GREEN"});
    world.hook(first, "Stop", late).await;
    world.exits(&id, 0).await;
    let read = world.calls.read(shell, &id).await;
    assert_eq!(read, Ok(Read::Answer("RED".into())));
}

/// Worker `x` with `one` held through an Esc, and a send of `two` whose
/// delivery of `one` is inside the adapter.
async fn delivering_what_an_esc_left(
    world: &World,
    shell: SessionId,
) -> (String, tokio::task::JoinHandle<Result<Sent, CallError>>) {
    let id = world.start(shell, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(shell, &id, "one").await, Ok(Sent::Held));
    lock(&world.adapters.delivered).clear();
    world.hook(world.session(&id), "Interrupt", json!({})).await;
    world.adapters.deliver_gate.close();
    let two = world.sending(shell, &id, "two").await;
    world.adapters.deliver_gate.holds(1).await;
    (id, two)
}

/// What the adapter took, without the sender lines.
fn texts(world: &World) -> Vec<String> {
    let texts = world.delivered().into_iter();
    texts
        .map(|(_, text)| text.split_once('\n').unwrap().1.to_owned())
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_send_that_loses_its_client_loses_no_message() {
    let world = world();
    let shell = world.shell();
    let (id, two) = delivering_what_an_esc_left(&world, shell).await;
    two.abort();
    settle().await;
    let three = world.sending(shell, &id, "three").await;
    world.adapters.deliver_gate.release(10);
    assert_eq!(three.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(texts(&world), ["one", "two", "three"]);
    assert_eq!(world.state(shell, &id).await, CallState::Working);
    assert_eq!(world.stops(&id, "done").await.stdout, "");
}

#[tokio::test(start_paused = true)]
async fn a_turn_that_ends_during_a_delivery_does_not_get_the_same_message() {
    let world = world();
    let shell = world.shell();
    let (id, two) = delivering_what_an_esc_left(&world, shell).await;
    let session = world.session(&id);
    world.hook(session, "UserPromptSubmit", json!({})).await;
    assert_eq!(world.stops(&id, "typed").await.stdout, "");
    world.adapters.deliver_gate.release(10);
    assert_eq!(two.await.unwrap(), Ok(Sent::Delivered));
    assert_eq!(texts(&world), ["one", "two"]);
    assert_eq!(world.stops(&id, "done").await.stdout, "");
}

#[tokio::test(start_paused = true)]
async fn a_worker_that_is_closing_gets_no_message_and_its_end_counts_them() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(root, &id, "more").await, Ok(Sent::Held));
    lock(&world.adapters.delivered).clear();
    assert_eq!(world.calls.stop(root, &id).await, Ok(()));
    assert_eq!(world.stops(&id, "late").await.stdout, "");
    let refused = world.calls.send(root, &id, "too late").await;
    assert_eq!(refused, Err(CallError::NotRunning));
    world.exits(&id, 0).await;
    let end = format!("[tauminus from {id}]\nstopped\nnot delivered: 1 held message");
    assert_eq!(world.delivered(), [(0, end)]);
}

#[tokio::test(start_paused = true)]
async fn a_task_its_run_never_took_does_not_go_to_the_next_run() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "first").await;
    world.works(&id).await;
    world.exits(&id, 0).await;
    let not_in_args = &world.adapters.task_not_in_args;
    not_in_args.store(true, Ordering::SeqCst);
    let sent = world.sending(shell, &id, "second").await;
    assert!(!sent.is_finished());
    // Before its CLI has started.
    world.exits(&id, 1).await;
    assert_eq!(sent.await.unwrap(), Err(CallError::NotRunning));
    not_in_args.store(false, Ordering::SeqCst);
    let sent = world.calls.send(shell, &id, "third").await;
    assert_eq!(sent, Ok(Sent::Delivered));
    world.works(&id).await;
    assert_eq!(world.tasks(), ["first", "second", "third"]);
    assert!(world.delivered().is_empty());
}

#[tokio::test(start_paused = true)]
async fn an_agent_whose_link_cannot_be_saved_does_not_open() {
    let world = world();
    let root = world.root(0).await;
    let row = |n: usize| AgentLinkRecord {
        session: format!("{n:032x}"),
        parent: None,
        conversation: None,
    };
    let used = world.links().await.len();
    for n in used..MAX_AGENT_LINKS {
        world.store.put_agent_link(row(n)).await.unwrap();
    }
    let id = world.start(root, "x").await;
    let status = changed(world.calls.wait(root, Some(&id)).await.unwrap());
    let ended = (status.state, report(&status).0);
    assert_eq!(ended, (CallState::Ended, "error"));
    let why = report(&status).2.unwrap();
    assert!(why.contains("agent links"), "{why}");
    assert!(world.launches().is_empty());
    let agent = NewAgent {
        session: shell_id(0x20),
        token: LaunchToken::from_bytes([0xe5; 16]),
        cli: AgentCli::ClaudeCode,
        host: HostRef::Local,
        folder: Some("/src/shop".into()),
    };
    let refused = world
        .calls
        .register(agent.clone(), |events| Ok(world.adapters.adapter(events)))
        .await
        .unwrap_err();
    assert_eq!(refused.code(), "failed");
    assert_eq!(world.ids(root).await, ["e0e0e0e0", id.as_str()]);
    // With room again both open, and are stored whole.
    world
        .store
        .delete_agent_link(row(used).session)
        .await
        .unwrap();
    let id = world.start(root, "y").await;
    world.works(&id).await;
    let session = world.session(&id).hex();
    let saved = world.links().await;
    let saved = saved.iter().find(|(own, ..)| *own == session).unwrap();
    assert_eq!(saved.1.as_deref(), Some(root.hex().as_str()));
    assert_eq!(saved.2, Some(format!("conv-{id}")));
}

#[tokio::test(start_paused = true)]
async fn an_end_counts_held_messages_whose_run_did_not_open() {
    let world = world();
    let root = world.root(0).await;
    let id = world.headless(root, "x").await;
    world.works(&id).await;
    assert_eq!(world.calls.send(root, &id, "one").await, Ok(Sent::Held));
    world.launcher.open_gate.close();
    *lock(&world.launcher.open_error) = Some("boom".into());
    world.exits(&id, 0).await;
    world.launcher.open_gate.holds(1).await;
    world.calls.close_requested(world.session(&id));
    world.launcher.open_gate.release(1);
    settle().await;
    let end = format!("[tauminus from {id}]\nclosed by the user\nnot delivered: 1 held message");
    assert_eq!(world.delivered().pop(), Some((0, end)));
}

#[tokio::test(start_paused = true)]
async fn a_wait_carries_the_count_of_dropped_messages() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "x").await;
    world.works(&id).await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(root, &id, "more").await, Ok(Sent::Held));
    let wait = world.waiting(root, Some(&id)).await;
    world.exits(&id, 0).await;
    let status = changed(wait.await.unwrap().unwrap());
    assert_eq!(status.report.unwrap().dropped, 1);
}

#[tokio::test(start_paused = true)]
async fn an_end_during_a_delivery_counts_what_was_not_delivered() {
    let world = world();
    let shell = world.shell();
    let (id, two) = delivering_what_an_esc_left(&world, shell).await;
    world.exits(&id, 0).await;
    world.adapters.deliver_gate.release(10);
    let _ = two.await.unwrap();
    let status = changed(world.calls.wait(shell, Some(&id)).await.unwrap());
    assert_eq!(status.report.unwrap().dropped, 1);
    assert_eq!(texts(&world), ["one"], "nothing goes to an ended worker");
}

#[tokio::test(start_paused = true)]
async fn an_early_send_follows_the_task_into_the_stop_hook() {
    let world = world();
    let shell = world.shell();
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    lock(&world.adapters.replies).extend([Ok(Delivery::Hold), Ok(Delivery::Hold)]);
    let id = world.start(shell, "FIRST").await;
    assert_eq!(world.calls.send(shell, &id, "SECOND").await, Ok(Sent::Held));
    world.works(&id).await;
    let reply = world.stops(&id, "typed").await;
    assert_eq!(
        reply.stdout,
        "[tauminus from a0000000]\nFIRST\n[tauminus from a0000000]\nSECOND"
    );
    assert_eq!(world.stops(&id, "done").await.stdout, "");
}

#[tokio::test(start_paused = true)]
async fn a_send_while_launching_cannot_overtake_the_task() {
    for in_args in [false, true] {
        let world = world();
        let shell = world.shell();
        world
            .adapters
            .task_not_in_args
            .store(!in_args, Ordering::SeqCst);
        world.adapters.launch_gate.close();
        let id = world.start(shell, "FIRST").await;
        world.adapters.launch_gate.holds(1).await;
        let sent = world.sending(shell, &id, "SECOND").await;
        assert!(world.delivered().is_empty());
        world.launcher.open_gate.close();
        world.adapters.launch_gate.release(1);
        world.launcher.open_gate.holds(1).await;
        world.works(&id).await;
        assert!(world.delivered().is_empty());
        world.launcher.open_gate.release(1);
        settle().await;
        assert_eq!(sent.await.unwrap(), Ok(Sent::Held));
        let expected = if in_args {
            &["SECOND"][..]
        } else {
            &["FIRST", "SECOND"]
        };
        assert_eq!(texts(&world), expected);
        assert_eq!(world.stops(&id, "done").await.stdout, "");
    }
}

#[tokio::test(start_paused = true)]
async fn a_task_waiting_for_delivery_never_starts_after_stop_or_exit() {
    for stop in [true, false] {
        let world = world();
        let shell = world.shell();
        world
            .adapters
            .task_not_in_args
            .store(true, Ordering::SeqCst);
        let id = world.start(shell, "FIRST").await;
        let session = world.session(&id);
        let order = Arc::clone(&world.calls.lock().agents[&session].order);
        let guard = order.lock().await;
        world.works(&id).await;
        if stop {
            world.calls.stop(shell, &id).await.unwrap();
        } else {
            world.exits(&id, 0).await;
        }
        drop(guard);
        settle().await;
        assert!(world.delivered().is_empty());
    }
}

#[tokio::test(start_paused = true)]
async fn a_named_turn_stopped_by_report_cannot_take_the_next_turns_messages() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "FIRST").await;
    let session = world.session(&id);
    world
        .hook(session, "UserPromptSubmit", json!({"turn":"t1"}))
        .await;
    world.calls.report(
        session,
        AgentEvent::Stopped(Reason::Finished, Some("BLUE".into())),
    );
    world
        .hook(session, "UserPromptSubmit", json!({"turn":"t2"}))
        .await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(root, &id, "SECOND").await, Ok(Sent::Held));
    assert_eq!(stops_turn(&world, &id, "t1", "OLD").await, "");
    assert_eq!(world.state(root, &id).await, CallState::Working);
    assert_eq!(
        stops_turn(&world, &id, "t2", "GREEN").await,
        "[tauminus from e0e0e0e0]\nSECOND"
    );
    assert_eq!(results(&world), ["BLUE", "GREEN"]);
}

#[tokio::test(start_paused = true)]
async fn a_resumed_task_outside_the_arguments_waits_for_the_channel() {
    let world = world();
    let shell = world.shell();
    let id = world.headless(shell, "x").await;
    world.works(&id).await;
    world.exits(&id, 0).await;
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    world.adapters.deliver_gate.close();
    let sent = world.sending(shell, &id, "FIRST").await;
    world.works(&id).await;
    world.adapters.deliver_gate.holds(1).await;
    assert!(!sent.is_finished());
    assert_eq!(world.calls.send(shell, &id, "SECOND").await, Ok(Sent::Held));
    world.adapters.deliver_gate.release(2);
    assert_eq!(sent.await.unwrap(), Ok(Sent::Delivered));
    world.exits(&id, 0).await;
    world.works(&id).await;
    assert_eq!(texts(&world), ["FIRST", "SECOND"]);
}

#[tokio::test(start_paused = true)]
async fn a_headless_hold_keeps_the_task_ahead_of_the_next_message() {
    let world = world();
    let shell = world.shell();
    world
        .adapters
        .task_not_in_args
        .store(true, Ordering::SeqCst);
    let id = world.headless(shell, "FIRST").await;
    assert_eq!(world.calls.send(shell, &id, "SECOND").await, Ok(Sent::Held));
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    world.works(&id).await;
    world.exits(&id, 0).await;
    assert_eq!(
        world.tasks(),
        ["FIRST", "FIRST\n[tauminus from a0000000]\nSECOND"]
    );
}

#[tokio::test(start_paused = true)]
async fn the_first_stop_hook_after_a_report_only_takes_what_that_turn_held() {
    let world = world();
    let root = world.root(0).await;
    let id = world.start(root, "FIRST").await;
    let session = world.session(&id);
    world
        .hook(session, "UserPromptSubmit", json!({"turn":"t1"}))
        .await;
    lock(&world.adapters.replies).push_back(Ok(Delivery::Hold));
    assert_eq!(world.calls.send(root, &id, "SECOND").await, Ok(Sent::Held));
    world.calls.report(
        session,
        AgentEvent::Stopped(Reason::Finished, Some("BLUE".into())),
    );
    assert_eq!(
        stops_turn(&world, &id, "t1", "OLD").await,
        "[tauminus from e0e0e0e0]\nSECOND"
    );
    assert_eq!(results(&world), ["BLUE"]);
    assert_eq!(world.state(root, &id).await, CallState::Working);
}

#[tokio::test(start_paused = true)]
async fn a_second_stop_cannot_reopen_delivery_after_the_first_succeeded() {
    let world = world();
    let shell = world.shell();
    let id = world.start(shell, "FIRST").await;
    world.works(&id).await;
    world.calls.stop(shell, &id).await.unwrap();
    lock(&world.terminals.live).remove(&world.session(&id));
    assert_eq!(
        world.calls.stop(shell, &id).await,
        Err(CallError::NotRunning)
    );
    assert_eq!(
        world.calls.send(shell, &id, "SECOND").await,
        Err(CallError::NotRunning)
    );
    assert!(world.delivered().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_resumed_task_reports_a_hold_or_a_channel_error() {
    for reply in [Ok(Delivery::Hold), Err("no channel".to_owned())] {
        let world = world();
        let shell = world.shell();
        let id = world.headless(shell, "x").await;
        world.works(&id).await;
        world.exits(&id, 0).await;
        world
            .adapters
            .task_not_in_args
            .store(true, Ordering::SeqCst);
        lock(&world.adapters.replies).push_back(reply.clone());
        let sent = world.sending(shell, &id, "FIRST").await;
        world.works(&id).await;
        assert_eq!(
            sent.await.unwrap(),
            reply.map(|_| Sent::Held).map_err(CallError::CannotReceive)
        );
    }
}

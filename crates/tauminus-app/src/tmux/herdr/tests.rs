// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Attach and Start core against a model of the host's Herdr core that
//! answers the exact commands the app sends and counts every core it starts
//! (ADR 0044, "Start safety", the tests it names).

use std::sync::Mutex as StdMutex;

use tauminus_domain::{EnvVar, RuntimeId, RuntimeInstance, SessionOptions};

use super::super::tests::Sink;
use super::*;
use crate::fakes::{login, prompter};
use crate::host_access::{LoginSource, SshHosts};
use crate::ports::{
    BoxFuture, ControlChannel, Credentials, ForwardHandle, ScriptOutcome, SftpPort, SshConnector,
    TunnelError,
};
use crate::{Connections, LiveKey, SessionConfig};

/// The host's Herdr core, as far as `hc` shows it.
#[derive(Debug, Clone)]
struct Core {
    running: bool,
    id: String,
    version: String,
    /// When the running core started, on the model's clock.
    started_ms: u64,
    /// Address and creation time of each terminal, and whether it is live.
    terminals: Vec<(u32, u64, bool)>,
    /// Cores the Herdr commands started.
    starts: u32,
    /// The running core's process: each start takes the next.
    pid: u32,
}

impl Core {
    fn now() -> u64 {
        u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis(),
        )
        .unwrap()
    }

    fn live() -> Self {
        Self {
            running: true,
            id: "core-1".into(),
            version: "0.1.22".into(),
            // Up for a minute already.
            started_ms: Self::now() - 60_000,
            terminals: vec![(1, 1_700_000_000_123, true), (2, 1_700_000_000_456, false)],
            starts: 0,
            pid: 7,
        }
    }

    /// Every `hc` command but `server stop` starts a stopped core, which
    /// resumes kept terminals as fresh shells: new creation times.
    fn ensure(&mut self) {
        if !self.running {
            self.running = true;
            self.started_ms = Self::now();
            self.starts += 1;
            self.pid += 1;
            for terminal in &mut self.terminals {
                terminal.1 += 1;
            }
        }
    }

    fn status(&self) -> String {
        format!(
            r#"{{"core":{{"id":"{}","name":"db"}},"version":"{}","pid":{},"uptime_ms":{},"holders":[],"live":1,"finished":0}}"#,
            self.id,
            self.version,
            self.pid,
            Self::now() - self.started_ms
        )
    }

    /// What `hc get tN` prints: the whole record, or a `not_found` error.
    fn get(&self, address: &str) -> (u8, String) {
        let n: u32 = address[1..].parse().unwrap();
        match self.terminals.iter().find(|t| t.0 == n) {
            Some((_, created, live)) => (
                0,
                format!(
                    r#"{{"address":"t{n}","name":"term{n}","labels":{{"herdr.space":"s1"}},"argv":["bash"],"cwd":"/srv","state":"{}","created_ms":{created},"screen":"$ ","cols":80,"rows":24}}"#,
                    if *live { "live" } else { "finished" }
                ),
            ),
            None => (
                1,
                format!(
                    r#"{{"error":{{"kind":"not_found","message":"no terminal {address}","hint":""}}}}"#
                ),
            ),
        }
    }
}

type Hook = Box<dyn FnOnce(&mut Core) + Send>;

struct HostState {
    core: Core,
    /// Runs once, right after the Rescan answered.
    after_rescan: Option<Hook>,
    /// Commands the app sent: the action word or `attach tN`.
    seen: Vec<String>,
    /// The names of the saved variables each attach's PTY was given.
    pty_env: Vec<Vec<String>>,
    installed: bool,
}

#[derive(Clone)]
struct Host(Arc<StdMutex<HostState>>);

impl Host {
    fn state(&self) -> std::sync::MutexGuard<'_, HostState> {
        lock(&self.0)
    }

    /// The framed answer of the fixed script for `words`: the action, and a
    /// Rescan's terminal.
    fn answer(&self, words: &[String]) -> String {
        let mut state = self.state();
        let action = words[0].as_str();
        state.seen.push(action.to_owned());
        if !state.installed {
            return "#absent\n".into();
        }
        let block = |status: u8, body: &str| format!("#out {status} {}\n{body}\n", body.len());
        let mut out = "#client herdr-core\n".to_owned();
        state.core.ensure();
        out.push_str(&block(0, &state.core.status()));
        if action == "rescan" {
            let (status, body) = state.core.get(&words[1]);
            out.push_str(&block(status, &body));
            if let Some(hook) = state.after_rescan.take() {
                hook(&mut state.core);
            }
        }
        out
    }
}

/// The last word of a command the app built, unquoted: the terminal address
/// of an attach.
fn last_word(command: &str) -> String {
    command
        .rsplit(' ')
        .next()
        .unwrap()
        .trim_matches('\'')
        .to_owned()
}

/// The script's arguments in a command the app built, unquoted: the action
/// word and what follows it.
fn script_words(command: &str) -> Vec<String> {
    let words: Vec<String> = command
        .split(' ')
        .map(|w| w.trim_matches('\'').to_owned())
        .collect();
    let at = words
        .iter()
        .rposition(|w| ["rescan", "status", "start"].contains(&w.as_str()))
        .expect("an action word");
    words[at..].to_vec()
}

struct ExecChannel(Host, StdMutex<Option<String>>);

impl ControlChannel for ExecChannel {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        *lock(&self.1) = Some(command);
        // The command takes a moment, so a core it starts is younger than it.
        Box::pin(async {
            tokio::time::sleep(Duration::from_millis(5)).await;
            Ok(())
        })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        let command = lock(&self.1).take().unwrap_or_default();
        let text = self.0.answer(&script_words(&command));
        let (to_app, events) = mpsc::channel(8);
        let (input, _inputs) = mpsc::channel(1);
        to_app
            .try_send(TerminalEvent::Output(text.into_bytes()))
            .unwrap();
        to_app
            .try_send(TerminalEvent::Exited { code: Some(0) })
            .unwrap();
        TerminalStream {
            input,
            events,
            terminator: Box::new(attach::NoTerminator),
        }
    }

    fn close(self: Box<Self>) -> BoxFuture<'static, ()> {
        Box::pin(async {})
    }
}

impl SshConnection for Host {
    fn open_shell<'a>(
        &'a self,
        _size: TerminalSize,
        options: &'a SessionOptions,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        let address = last_word(options.command.as_deref().expect("an attach command"));
        Box::pin(async move {
            // Step 2 takes a moment, so the check comes measurably after the Rescan.
            tokio::time::sleep(Duration::from_millis(10)).await;
            let (to_app, events) = mpsc::channel(64);
            let (input, mut inputs) = mpsc::channel(8);
            tokio::spawn(async move { while inputs.recv().await.is_some() {} });
            let live = {
                let mut state = self.state();
                state.seen.push(format!("attach {address}"));
                state
                    .pty_env
                    .push(options.env.iter().map(|v| v.name().to_owned()).collect());
                state.core.ensure();
                let n: u32 = address[1..].parse().unwrap();
                state.core.terminals.iter().any(|t| t.0 == n && t.2)
            };
            if live {
                // The client asks the display first, then writes its proof
                // once the core accepted, here split across two reads.
                to_app
                    .try_send(TerminalEvent::Output(
                        b"\x1b]11;?\x07\x1b[c\x1b[?10".to_vec(),
                    ))
                    .unwrap();
                to_app
                    .try_send(TerminalEvent::Output(b"04h\x1b[H$ screen".to_vec()))
                    .unwrap();
                tokio::spawn(async move {
                    let _keep = to_app;
                    std::future::pending::<()>().await;
                });
            } else {
                to_app
                    .try_send(TerminalEvent::Output(
                        format!("\x1b[31merror: no terminal {address}\x1b[0m\r\nhint: pass an address like t7\r\n")
                            .into_bytes(),
                    ))
                    .unwrap();
                to_app
                    .try_send(TerminalEvent::Exited { code: Some(1) })
                    .unwrap();
            }
            Ok(TerminalStream {
                input,
                events,
                terminator: Box::new(attach::NoTerminator),
            })
        })
    }

    fn open_control<'a>(
        &'a self,
        _command: &'a str,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn open_session(&self) -> BoxFuture<'_, Result<Box<dyn ControlChannel>, ConnectError>> {
        let host = self.clone();
        Box::pin(async move {
            Ok(Box::new(ExecChannel(host, StdMutex::new(None))) as Box<dyn ControlChannel>)
        })
    }

    fn start_forward<'a>(
        &'a self,
        _forward: &'a tauminus_domain::Forward,
    ) -> BoxFuture<'a, Result<ForwardHandle, TunnelError>> {
        Box::pin(async { Err(TunnelError::Closed) })
    }

    fn open_sftp(&self) -> BoxFuture<'_, Result<Arc<dyn SftpPort>, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn is_open(&self) -> bool {
        true
    }

    fn closed(&self) -> BoxFuture<'_, ()> {
        Box::pin(std::future::pending())
    }
}

struct Connector(Host);

impl SshConnector for Connector {
    fn connection<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        let host = self.0.clone();
        Box::pin(async move { Ok(Arc::new(host) as Arc<dyn SshConnection>) })
    }

    fn connect_with<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _size: TerminalSize,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
    ) -> BoxFuture<'a, Result<TerminalStream, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn run_script<'a>(
        &'a self,
        _target: &'a tauminus_domain::SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _script: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
}

struct NoLogins;

impl LoginSource for NoLogins {
    fn login<'a>(&'a self, _: &'a tauminus_domain::HostId) -> BoxFuture<'a, Result<Login, String>> {
        Box::pin(async { Err("no background login".into()) })
    }

    fn live_key<'a>(
        &'a self,
        _: &'a tauminus_domain::HostId,
    ) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async { Err("no background login".into()) })
    }
}

struct Rig {
    host: Host,
    tmuxes: TmuxSessions,
    connections: Arc<Connections>,
    access: SshHosts,
    login: Login,
}

fn rig(core: Core) -> Rig {
    let host = Host(Arc::new(StdMutex::new(HostState {
        core,
        after_rescan: None,
        seen: Vec::new(),
        pty_env: Vec::new(),
        installed: true,
    })));
    // The host has a saved variable that would point Herdr at another core.
    let mut login = login("db", "db.example");
    login.target.session.env = vec![EnvVar::parse("XDG_CONFIG_HOME", "/srv/other").unwrap()];
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let connections = Arc::new(Connections::new(Arc::new(Connector(host.clone()))));
    Rig {
        access: SshHosts::new(Arc::new(NoLogins), Arc::clone(&connections)),
        tmuxes: TmuxSessions::new(sessions),
        connections,
        login,
        host,
    }
}

impl Rig {
    fn key(&self, core: &str, address: &str) -> SessionKey {
        SessionKey::new(
            HostRef::Saved(self.login.host.clone()),
            RuntimeInstance::herdr(core).unwrap(),
            RuntimeId::parse(address).unwrap(),
        )
    }

    async fn attach(&self, key: &SessionKey, witness: Option<u64>) -> Result<Attached, HerdrError> {
        self.attach_into(key, witness, Sink::default()).await
    }

    async fn attach_into(
        &self,
        key: &SessionKey,
        witness: Option<u64>,
        sink: Sink,
    ) -> Result<Attached, HerdrError> {
        let dial = self
            .connections
            .reserve_dial(&self.login.host)
            .await
            .unwrap();
        self.tmuxes
            .attach_herdr(
                dial,
                &self.login,
                AttachRequest {
                    key: key.clone(),
                    witness,
                    size: TerminalSize::new(100, 30).unwrap(),
                },
                prompter(),
                sink,
                &self.access,
            )
            .await
    }

    async fn start(&self) -> Result<(), HerdrError> {
        let dial = self
            .connections
            .reserve_dial(&self.login.host)
            .await
            .unwrap();
        self.tmuxes
            .start_herdr(dial, &self.login, prompter(), &self.access)
            .await
    }

    fn seen(&self) -> Vec<String> {
        self.host.state().seen.clone()
    }

    fn starts(&self) -> u32 {
        self.host.state().core.starts
    }
}

#[tokio::test]
async fn a_verified_terminal_attaches_after_the_three_steps_and_shows_its_screen() {
    let rig = rig(Core::live());
    let key = rig.key("core-1", "t1");
    let sink = Sink::default();
    let attached = rig
        .attach_into(&key, Some(1_700_000_000_123), sink.clone())
        .await
        .unwrap();
    assert_eq!(attached.key, key);
    assert_eq!(attached.witness, 1_700_000_000_123);
    assert!(matches!(attached.how, AttachedHow::Pty(_)));
    // The tab's names come from the record the check verified.
    assert_eq!(
        attached.origin,
        Some(HerdrOrigin {
            session: "term1".into(),
            space: Some("s1".into()),
        })
    );
    assert_eq!(rig.seen(), ["rescan", "attach t1", "status"]);
    // The PTY selects its core as the checks did: no saved variables.
    assert_eq!(rig.host.state().pty_env, [Vec::<String>::new()]);
    // What the client drew from its proof on reaches the view; its
    // questions to the display before it do not.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(sink.bytes(), b"[?1004h[H$ screen");
    assert!(rig.tmuxes.is_open(&key));
    // A second attach of the open key is refused before anything runs.
    assert!(matches!(
        rig.attach(&key, Some(1_700_000_000_123)).await,
        Err(HerdrError::AlreadyOpen)
    ));
    assert_eq!(rig.seen().len(), 3);
    assert_eq!(rig.starts(), 0);
}

#[tokio::test]
async fn a_key_that_no_longer_holds_attaches_nothing() {
    let rig = rig(Core::live());
    let cases = [
        (
            rig.key("core-2", "t1"),
            1_700_000_000_123,
            HerdrChange::Reset,
        ),
        (
            rig.key("core-1", "t9"),
            1_700_000_000_123,
            HerdrChange::Gone,
        ),
        // Another core, which lacks the address too: the reset is named.
        (
            rig.key("core-2", "t9"),
            1_700_000_000_123,
            HerdrChange::Reset,
        ),
        (
            rig.key("core-1", "t1"),
            1_700_000_000_999,
            HerdrChange::WitnessChanged,
        ),
        (
            rig.key("core-1", "t2"),
            1_700_000_000_456,
            HerdrChange::Finished,
        ),
    ];
    for (key, witness, change) in cases {
        let error = rig.attach(&key, Some(witness)).await.unwrap_err();
        assert!(
            matches!(error, HerdrError::Changed(c) if c == change),
            "{error}"
        );
        assert!(!rig.tmuxes.is_open(&key));
    }
    // Only the Rescan ran: no client was opened for any of them.
    assert!(rig.seen().iter().all(|s| s == "rescan"), "{:?}", rig.seen());
}

#[tokio::test]
async fn a_core_that_exits_after_the_rescan_fails_at_step_2_and_counts_one_start() {
    let rig = rig(Core::live());
    // The core exits after the Rescan answered; the attach starts a new one,
    // whose fresh shells have new creation times, so t1 no longer exists as
    // the Rescan read it... and the address is gone from the new core.
    rig.host.state().after_rescan = Some(Box::new(|core: &mut Core| {
        core.running = false;
        core.terminals.retain(|t| t.0 != 1);
    }));
    let key = rig.key("core-1", "t1");
    let error = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap_err();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 2, cause } if cause == "no terminal t1"),
        "{error}"
    );
    assert_eq!(rig.starts(), 1, "exactly one start, from the attach");
    assert!(!rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn a_core_that_restarted_after_the_rescan_fails_at_step_3() {
    let rig = rig(Core::live());
    // The core exits after the Rescan; the attach starts another, which
    // resumes t1 under the same address.
    rig.host.state().after_rescan = Some(Box::new(|core: &mut Core| {
        core.running = false;
    }));
    let key = rig.key("core-1", "t1");
    let sink = Sink::default();
    let error = rig
        .attach_into(&key, Some(1_700_000_000_123), sink.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, HerdrError::Restarted), "{error}");
    assert_eq!(rig.starts(), 1);
    assert!(!rig.tmuxes.is_open(&key));
    assert!(sink.bytes().is_empty(), "nothing reaches the view");
}

#[tokio::test]
async fn a_core_reset_while_attaching_is_named_and_attaches_nothing() {
    let rig = rig(Core::live());
    rig.host.state().after_rescan = Some(Box::new(|core: &mut Core| core.id = "core-2".into()));
    let key = rig.key("core-1", "t1");
    let sink = Sink::default();
    let error = rig
        .attach_into(&key, Some(1_700_000_000_123), sink.clone())
        .await
        .unwrap_err();
    assert!(matches!(error, HerdrError::Reset), "{error}");
    assert!(!rig.tmuxes.is_open(&key));
    assert!(sink.bytes().is_empty(), "nothing reaches the view");
}

#[tokio::test]
async fn a_host_without_herdr_says_not_installed() {
    let rig = rig(Core::live());
    rig.host.state().installed = false;
    let key = rig.key("core-1", "t1");
    assert!(matches!(
        rig.attach(&key, Some(1_700_000_000_123)).await,
        Err(HerdrError::NotInstalled)
    ));
    assert!(matches!(rig.start().await, Err(HerdrError::NotInstalled)));
}

#[tokio::test]
async fn start_core_starts_a_stopped_core_once_and_leaves_a_running_one() {
    let mut core = Core::live();
    core.running = false;
    let rig = rig(core);
    rig.start().await.unwrap();
    assert_eq!(rig.starts(), 1);
    rig.start().await.unwrap();
    assert_eq!(rig.starts(), 1);
    assert_eq!(rig.seen(), ["start", "start"]);
}

#[tokio::test]
async fn an_attach_needs_a_creation_time_and_a_herdr_key() {
    let rig = rig(Core::live());
    let key = rig.key("core-1", "t1");
    assert!(matches!(
        rig.attach(&key, None).await,
        Err(HerdrError::CheckFailed(_))
    ));
    let tmux = SessionKey::new(
        HostRef::Saved(rig.login.host.clone()),
        RuntimeInstance::tmux(1, 2),
        RuntimeId::parse("$1").unwrap(),
    );
    assert!(matches!(
        rig.attach(&tmux, Some(1)).await,
        Err(HerdrError::CheckFailed(_))
    ));
    assert!(rig.seen().is_empty(), "nothing ran on the host");
}

#[tokio::test]
async fn a_core_the_rescan_itself_started_has_other_terminals_and_attaches_nothing() {
    let mut core = Core::live();
    core.running = false;
    let rig = rig(core);
    let key = rig.key("core-1", "t1");
    // The Rescan started the stopped core, which resumed t1 as a new shell.
    let error = rig.attach(&key, Some(1_700_000_000_123)).await.unwrap_err();
    assert!(
        matches!(error, HerdrError::Changed(HerdrChange::WitnessChanged)),
        "{error}"
    );
    assert_eq!(rig.seen(), ["rescan"], "no client was opened");
    assert_eq!(rig.starts(), 1);
    assert!(!rig.tmuxes.is_open(&key));
}

#[tokio::test]
async fn a_core_the_rescan_started_attaches_its_terminal_under_the_same_process() {
    let mut core = Core::live();
    core.running = false;
    let rig = rig(core);
    let key = rig.key("core-1", "t1");
    // A key read after that start: the same process answers step 3.
    let attached = rig.attach(&key, Some(1_700_000_000_124)).await.unwrap();
    assert_eq!(attached.key, key);
    assert_eq!(rig.seen(), ["rescan", "attach t1", "status"]);
    assert_eq!(rig.starts(), 1);
}

/// A PTY stream the test feeds by hand, and the sender that feeds it.
fn hand_stream() -> (TerminalStream, mpsc::Sender<TerminalEvent>) {
    let (to_app, events) = mpsc::channel(16);
    let (input, _inputs) = mpsc::channel(1);
    (
        TerminalStream {
            input,
            events,
            terminator: Box::new(attach::NoTerminator),
        },
        to_app,
    )
}

fn status(pid: u32, uptime_ms: u64) -> HerdrStatus {
    HerdrStatus {
        instance: RuntimeInstance::herdr("core-1").unwrap(),
        version: "0.1.22".into(),
        pid,
        uptime_ms,
    }
}

/// A check's answer, with when it was asked.
type Checked =
    std::pin::Pin<Box<dyn Future<Output = (Instant, Result<HerdrReply, HerdrError>)> + Send>>;

/// A check asked now, whose answer the host read at once and which arrives
/// `delay` later.
fn sampled_then_delayed(pid: u32, uptime_ms: u64, delay: Duration) -> impl FnOnce() -> Checked {
    move || {
        Box::pin(async move {
            let asked = Instant::now();
            tokio::time::sleep(delay).await;
            (asked, Ok(HerdrReply::Status(status(pid, uptime_ms))))
        })
    }
}

fn attached_stream() -> (TerminalStream, mpsc::Sender<TerminalEvent>) {
    let (stream, to_app) = hand_stream();
    to_app
        .try_send(TerminalEvent::Output(ATTACHED.to_vec()))
        .unwrap();
    (stream, to_app)
}

#[tokio::test]
async fn an_answer_slow_to_arrive_is_not_taken_for_a_restart() {
    // A core 2 s old, read again at once, whose answer takes 500 ms to
    // arrive: the same core, though more time passed than it aged.
    let (stream, _to_app) = attached_stream();
    let slow = sampled_then_delayed(7, 2_005, Duration::from_millis(500));
    assert!(
        confirm_herdr(stream, slow, Instant::now(), &status(7, 2_000))
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn another_core_process_or_too_little_ageing_is_a_restart() {
    // Another process, however long it has run.
    let (stream, _to_app) = attached_stream();
    let check = sampled_then_delayed(8, 90_000, Duration::ZERO);
    let error = confirm_herdr(stream, check, Instant::now(), &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, HerdrError::Restarted), "{error}");
    // The same process number, aged 10 ms over 500 ms that surely passed
    // between the two readings: a new core that reuses the number.
    let (stream, _to_app) = attached_stream();
    let check = sampled_then_delayed(7, 60_010, Duration::ZERO);
    let rescan_answered = Instant::now() - Duration::from_millis(500);
    let error = confirm_herdr(stream, check, rescan_answered, &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(matches!(error, HerdrError::Restarted), "{error}");
}

#[tokio::test]
async fn a_client_that_exits_while_the_status_runs_fails_the_attach() {
    let (stream, to_app) = hand_stream();
    to_app
        .try_send(TerminalEvent::Output(ATTACHED.to_vec()))
        .unwrap();
    // The client's end is queued by the time the answer is read.
    let exits = to_app.clone();
    let check = move || async move {
        exits
            .send(TerminalEvent::Exited { code: Some(0) })
            .await
            .unwrap();
        (Instant::now(), Ok(HerdrReply::Status(status(7, 60_000))))
    };
    let error = confirm_herdr(stream, check, Instant::now(), &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 3, .. }),
        "{error}"
    );
}

#[tokio::test]
async fn a_client_that_never_proves_the_attach_fails_at_step_2() {
    let (stream, to_app) = hand_stream();
    to_app
        .try_send(TerminalEvent::Output(b"]11;?[c".to_vec()))
        .unwrap();
    let check = || async { panic!("no check before the proof") };
    let error = confirm_herdr(stream, check, Instant::now(), &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 2, cause } if cause == "Herdr did not confirm the attach."),
        "{error}"
    );
    drop(to_app);
}

#[tokio::test]
async fn a_client_that_exits_without_an_error_line_is_not_given_a_cause() {
    let (stream, to_app) = hand_stream();
    to_app
        .try_send(TerminalEvent::Output(
            b"[2J$ something
"
            .to_vec(),
        ))
        .unwrap();
    to_app
        .try_send(TerminalEvent::Exited { code: Some(1) })
        .unwrap();
    let check = || async { panic!("no check before the proof") };
    let error = confirm_herdr(stream, check, Instant::now(), &status(7, 60_000))
        .await
        .err()
        .unwrap();
    assert!(
        matches!(&error, HerdrError::AttachFailed { step: 2, cause } if cause == "The Herdr client exited before it attached."),
        "{error}"
    );
}

#[test]
fn escape_sequences_are_dropped_from_a_client_message() {
    assert_eq!(
        strip_escapes(b"\x1b[31merror: x\x1b[0m\x1b]0;title\x07 y"),
        b"error: x y"
    );
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Attach and Start core against a model of the host's Herdr core that
//! answers the exact commands the app sends and counts every core it starts
//! (ADR 0044, "Start safety", the tests it names).

use std::sync::Mutex as StdMutex;

use tauminus_domain::{RuntimeId, RuntimeInstance, SessionOptions};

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
    /// The running core was started by one of those commands: it reports an
    /// uptime of 0, shorter than any time since a Rescan.
    fresh: bool,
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
            fresh: false,
        }
    }

    /// Every `hc` command but `server stop` starts a stopped core, which
    /// resumes kept terminals as fresh shells: new creation times.
    fn ensure(&mut self) {
        if !self.running {
            self.running = true;
            self.started_ms = Self::now();
            self.starts += 1;
            self.fresh = true;
            for terminal in &mut self.terminals {
                terminal.1 += 1;
            }
        }
    }

    fn status(&self) -> String {
        format!(
            r#"{{"core":{{"id":"{}","name":"db"}},"version":"{}","pid":7,"uptime_ms":{},"holders":[],"live":1,"finished":0}}"#,
            self.id,
            self.version,
            if self.fresh {
                0
            } else {
                Self::now() - self.started_ms
            }
        )
    }

    fn list(&self) -> String {
        let rows: Vec<String> = self
            .terminals
            .iter()
            .map(|(n, created, live)| {
                format!(
                    r#"{{"address":"t{n}","state":"{}","created_ms":{created},"cwd":"/srv","labels":{{}}}}"#,
                    if *live { "live" } else { "finished" }
                )
            })
            .collect();
        format!(
            r#"{{"terminals":[{}],"hidden_finished":0}}"#,
            rows.join(",")
        )
    }
}

type Hook = Box<dyn FnOnce(&mut Core) + Send>;

struct HostState {
    core: Core,
    /// Runs once, right after the Rescan answered.
    after_rescan: Option<Hook>,
    /// Commands the app sent: the action word or `attach tN`.
    seen: Vec<String>,
    installed: bool,
}

#[derive(Clone)]
struct Host(Arc<StdMutex<HostState>>);

impl Host {
    fn state(&self) -> std::sync::MutexGuard<'_, HostState> {
        lock(&self.0)
    }

    /// The framed answer of the fixed script for `action`.
    fn answer(&self, action: &str) -> String {
        let mut state = self.state();
        state.seen.push(action.to_owned());
        if !state.installed {
            return "#absent\n".into();
        }
        let block = |body: &str| format!("#out 0 {}\n{body}\n", body.len());
        let mut out = "#client herdr-core\n".to_owned();
        state.core.ensure();
        out.push_str(&block(&state.core.status()));
        if action == "rescan" {
            out.push_str(&block(&state.core.list()));
            if let Some(hook) = state.after_rescan.take() {
                hook(&mut state.core);
            }
        }
        out
    }
}

/// The last word of a command the app built, unquoted: the action or the
/// terminal address.
fn last_word(command: &str) -> String {
    command
        .rsplit(' ')
        .next()
        .unwrap()
        .trim_matches('\'')
        .to_owned()
}

struct ExecChannel(Host, StdMutex<Option<String>>);

impl ControlChannel for ExecChannel {
    fn exec(&self, command: String) -> BoxFuture<'_, Result<(), ConnectError>> {
        *lock(&self.1) = Some(command);
        Box::pin(async { Ok(()) })
    }

    fn stream(self: Box<Self>) -> TerminalStream {
        let command = lock(&self.1).take().unwrap_or_default();
        let text = self.0.answer(&last_word(&command));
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
                state.core.ensure();
                let n: u32 = address[1..].parse().unwrap();
                state.core.terminals.iter().any(|t| t.0 == n && t.2)
            };
            if live {
                to_app
                    .try_send(TerminalEvent::Output(b"\x1b[H$ screen".to_vec()))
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
        installed: true,
    })));
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let connections = Arc::new(Connections::new(Arc::new(Connector(host.clone()))));
    Rig {
        access: SshHosts::new(Arc::new(NoLogins), Arc::clone(&connections)),
        tmuxes: TmuxSessions::new(sessions),
        connections,
        login: login("db", "db.example"),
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
    assert_eq!(rig.seen(), ["rescan", "attach t1", "status"]);
    // What the client drew before the attach settled reaches the view.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(sink.bytes().ends_with(b"$ screen"));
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

#[test]
fn escape_sequences_are_dropped_from_a_client_message() {
    assert_eq!(
        strip_escapes(b"\x1b[31merror: x\x1b[0m\x1b]0;title\x07 y"),
        b"error: x y"
    );
}

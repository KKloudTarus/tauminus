// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Sessions on a host: the real helper behind a real OpenSSH server, whose
//! connections break. Skipped without sshd, except in CI.
#![cfg(unix)]

#[path = "../../tauminus-ssh/tests/support/mod.rs"]
mod support;

use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::*;
use tauminus_app::held::{HeldSession, HeldTerminal, attach};
use tauminus_app::held_host::{HostHolders, HostWay, Reached};
use tauminus_app::ports::{
    BoxFuture, KeptState, Repaint, SshConnection, SshConnector as _, TerminalEvent, TerminalInput,
    TerminalStream,
};
use tauminus_domain::hold::{HeldId, Launch, Nonce, Profile, Secret};
use tauminus_domain::{Route, SessionId, SshTarget, TerminalSize};
use tauminus_ssh::{AgentSource, HostKeyStore, RusshConnector};

const GUARD: &str = env!("CARGO_BIN_EXE_tauminus-guard");
const SOON: Duration = Duration::from_secs(30);

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0; N];
    let mut source = std::fs::File::open("/dev/urandom").unwrap();
    source.read_exact(&mut bytes).unwrap();
    bytes
}

/// A host with an account of its own: a home folder and the helper.
struct Host {
    sshd: Sshd,
    home: PathBuf,
    helper: PathBuf,
    client: Scratch,
    target: SshTarget,
}

impl Host {
    fn start(extra: &[&str]) -> Option<Self> {
        let sshd_bin = sshd_binary()?;
        let client = Scratch::new("held");
        keygen(
            &client.0,
            &["-q", "-t", "ed25519", "-N", "", "-f", "id", "-C", "test"],
        );
        let sshd = Sshd::start(
            &sshd_bin,
            &[&client.path("id.pub")],
            None,
            SshdOptions {
                extra: extra.iter().map(ToString::to_string).collect(),
                ..SshdOptions::default()
            },
        );
        // Short, for the path of a socket.
        let home = PathBuf::from(format!("/tmp/th-{:08x}", u32::from_be_bytes(random())));
        std::fs::create_dir(&home).unwrap();
        let home = home.canonicalize().unwrap();
        // sshd signs in as the user of these tests, whose home stays as it is.
        let helper = home.join("guard");
        let script = format!(
            "#!/bin/sh\nHOME={} SHELL=/bin/sh exec {GUARD} \"$@\"\n",
            home.display()
        );
        std::fs::write(&helper, script).unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();
        let auth = key_auth(&[client.path("id")]);
        let target = target(sshd.endpoint(), vec![], Route::Direct, auth);
        Some(Self {
            sshd,
            home,
            helper,
            client,
            target,
        })
    }

    /// An app that signs in when it has no connection.
    fn app(&self) -> Arc<App> {
        let known = self.client.path("known_hosts");
        let own = self.client.path("own_known_hosts");
        let store = HostKeyStore::new(vec![known], own);
        Arc::new(App {
            connector: RusshConnector::new(store, Some(self.client.0.clone()), AgentSource::None),
            target: self.target.clone(),
            helper: self.helper.to_str().unwrap().to_owned(),
            now: tokio::sync::Mutex::default(),
            down: AtomicBool::new(false),
            tries: Mutex::default(),
        })
    }

    fn helper(&self, args: &[&str]) -> String {
        #[expect(clippy::disallowed_methods, reason = "a test on its own thread")]
        let out = std::process::Command::new(&self.helper)
            .args(args)
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        for line in self.helper(&["hold-list"]).lines() {
            let line: serde_json::Value = serde_json::from_str(line).unwrap();
            if let Some(id) = line["id"].as_str() {
                self.helper(&["hold-stop", id]);
            }
        }
        let _ = std::fs::remove_dir_all(&self.home);
    }
}

struct App {
    connector: RusshConnector,
    target: SshTarget,
    helper: String,
    now: tokio::sync::Mutex<Option<Arc<dyn SshConnection>>>,
    /// The network is gone.
    down: AtomicBool,
    tries: Mutex<u32>,
}

impl HostWay for App {
    fn reach(&self) -> BoxFuture<'_, Result<Reached, String>> {
        Box::pin(async move {
            *self.tries.lock().unwrap() += 1;
            if self.down.load(Ordering::Relaxed) {
                return Err("the network is gone".into());
            }
            let mut now = self.now.lock().await;
            let open = now.clone().filter(|connection| connection.is_open());
            let connection = if let Some(open) = open {
                open
            } else {
                let made = self.connector.connection(
                    &self.target,
                    ScriptedPrompter::trust(),
                    Arc::default(),
                    false,
                );
                let made = made.await.map_err(|error| error.to_string())?;
                now.insert(made).clone()
            };
            Ok(Reached {
                connection,
                helper: self.helper.clone(),
            })
        })
    }

    fn nonce(&self) -> std::io::Result<Nonce> {
        Ok(random())
    }
}

const KEY: Secret = Secret::from_bytes([5; 32]);

fn session(id: HeldId, size: Option<TerminalSize>) -> HeldSession {
    HeldSession {
        id,
        secret: KEY.of_session(id),
        size,
        client: random(),
        profile: None,
    }
}

/// Opens the account's shell as the app would.
async fn open(app: &Arc<App>) -> (HeldId, HeldTerminal) {
    let id = HeldId::from_bytes(random());
    let holders = HostHolders::new(app.clone());
    let waiting = holders
        .start(&Launch {
            session: id,
            secret: KEY.of_session(id),
            argv: Vec::new(),
            arg0: None,
            cwd: Vec::new(),
            account: true,
            env: vec![(b"TERM".to_vec(), b"xterm-256color".to_vec())],
            size: TerminalSize::default(),
            folder: Vec::new(),
            profile: Profile::default(),
            full_access: false,
            history: Launch::HISTORY,
            note: b"mine".to_vec(),
        })
        .await
        .unwrap();
    let dial = holders.dial(id, Some(waiting.socket));
    let size = Some(TerminalSize::default());
    let held = attach(dial, session(id, size)).await.unwrap();
    (id, held)
}

/// What the terminal shows, as its events come.
struct Screen {
    stream: TerminalStream,
    text: String,
}

impl Screen {
    fn new(held: HeldTerminal) -> Self {
        Self {
            stream: held.stream,
            text: String::new(),
        }
    }

    async fn type_in(&self, words: &str) {
        let input = TerminalInput::Data(words.as_bytes().to_vec());
        self.stream.input.send(input).await.unwrap();
    }

    /// The last event, or none while the text comes.
    async fn until(&mut self, words: &str) -> Option<TerminalEvent> {
        let come = async {
            while !self.text.contains(words) {
                match self.stream.events.recv().await {
                    Some(
                        TerminalEvent::Output(bytes)
                        | TerminalEvent::Repaint(Repaint::Bytes(bytes)),
                    ) => {
                        self.text.push_str(&String::from_utf8_lossy(&bytes));
                    }
                    Some(TerminalEvent::Resized(_) | TerminalEvent::Repaint(_)) => {}
                    last => return last,
                }
            }
            None
        };
        let come = tokio::time::timeout(SOON, come).await;
        come.unwrap_or_else(|_| panic!("no {words:?} in {:?}", self.text))
    }
}

fn runtime() -> tokio::runtime::Runtime {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all().build().unwrap()
}

fn shown(id: HeldId) -> SessionId {
    SessionId::new(u128::from_be_bytes(*id.as_bytes()))
}

/// Everything a user does with a shell on a host, over a link that breaks.
fn a_shell_outlives_its_connections(host: &Host) {
    runtime().block_on(async {
        let app = host.app();
        let (id, held) = open(&app).await;
        assert_eq!(held.note, b"mine");
        let mut screen = Screen::new(held);
        screen.type_in("kept=yes; echo \"in $PWD\"\n").await;
        let home = host.home.to_str().unwrap().to_owned();
        assert!(screen.until(&format!("in {home}")).await.is_none());

        // The connection breaks while the program prints. No line is lost.
        let count = "n=0; while [ $n -lt 300 ]; do n=$((n+1)); echo \"<$n>\"; sleep 0.01; done\n";
        screen.type_in(count).await;
        screen.until("<50>").await;
        host.sshd.kill_sessions();
        assert!(screen.until("<300>").await.is_none());
        let lines: Vec<u32> = (screen.text.split('<').skip(1))
            .filter_map(|part| part.split_once('>')?.0.parse().ok())
            .collect();
        assert_eq!(lines, (1..=300).collect::<Vec<_>>());

        // What is typed without a network arrives with it.
        app.down.store(true, Ordering::Relaxed);
        host.sshd.kill_sessions();
        screen.type_in("echo \"still $kept\"\n").await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        let tries = *app.tries.lock().unwrap();
        app.down.store(false, Ordering::Relaxed);
        assert!(screen.until("still yes").await.is_none());
        assert!(tries < 30, "{tries} tries in two seconds");

        // The app dies. The next one finds the shell and its screen.
        drop(screen);
        drop(app);
        let next = host.app();
        let holders = HostHolders::new(next.clone());
        let kept = holders.list().await.unwrap();
        assert_eq!(kept.len(), 1);
        assert_eq!((kept[0].id, kept[0].state), (shown(id), KeptState::Here));
        let held = attach(holders.dial(id, None), session(id, None)).await;
        let mut screen = Screen::new(held.unwrap());
        assert!(screen.until("still yes").await.is_none());
        screen.type_in("echo \"again $kept\"; exit 3\n").await;
        let end = screen.until("nothing more comes").await;
        assert!(screen.text.contains("again yes"), "{:?}", screen.text);
        assert!(
            matches!(end, Some(TerminalEvent::Exited { code: Some(3) })),
            "{end:?}"
        );
        // Its end is known, so nothing stays on the host.
        drop(screen);
        tokio::time::timeout(SOON, async {
            while !holders.list().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .unwrap();
    });
}

#[test]
fn a_shell_on_a_host_outlives_its_connections() {
    let Some(host) = Host::start(&[]) else { return };
    a_shell_outlives_its_connections(&host);
}

#[test]
fn a_shell_outlives_its_connections_where_sockets_are_forbidden() {
    let Some(host) = Host::start(&["AllowStreamLocalForwarding no"]) else {
        return;
    };
    a_shell_outlives_its_connections(&host);
}

#[test]
fn a_dead_holder_on_a_host_is_told_as_lost() {
    let Some(host) = Host::start(&[]) else { return };
    runtime().block_on(async {
        let app = host.app();
        let (id, held) = open(&app).await;
        let mut screen = Screen::new(held);
        screen.type_in("echo up\n").await;
        screen.until("up").await;
        let line: serde_json::Value =
            serde_json::from_str(host.helper(&["hold-list"]).trim()).unwrap();
        assert_eq!(line["id"], id.to_string());
        let holder = i32::try_from(line["record"]["holder"].as_i64().unwrap()).unwrap();
        let holder = nix::unistd::Pid::from_raw(holder);
        nix::sys::signal::kill(holder, nix::sys::signal::Signal::SIGKILL).unwrap();
        let end = screen.until("nothing more comes").await;
        assert!(matches!(end, Some(TerminalEvent::Lost)), "{end:?}");
        // What is left goes once the app has noted the loss.
        drop(screen);
        let gone = async {
            while !host.helper(&["hold-list"]).is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(SOON, gone).await.unwrap();
    });
}

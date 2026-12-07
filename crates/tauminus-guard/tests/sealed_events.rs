// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The desktop broker talks directly to the helper over pipes in place of SSH.
//! The hook's exit status and the encrypted store are both observable here.

#![cfg(unix)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tauminus_app::guard_broker::{
    Availability, BrokerTransport, Expected, ExpectedHelper, GuardBroker, GuardDeps, LiveInfo,
    OpenError, Opened, PolicyError, PolicySource, Snapshot, Unavailable,
};
use tauminus_app::ports::{
    BoxFuture, Secret, TerminalEvent, TerminalInput, TerminalStream, Terminator,
};
use tauminus_app::vault::{DEFAULT_IDLE, Vault};
use tauminus_domain::HostId;
use tauminus_domain::agent_journal::{HELPER_PROTOCOL, HELPER_VERSION};
use tauminus_store::vault::{Kdf, VaultFile};
use tauminus_store::{FileGuardEventStore, FileVaultBackend, OsKeychain, SealedGuardAudit};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::process::Command;
use tokio::sync::{Notify, mpsc};
use tokio::time::{sleep, timeout};

const HELPER: &str = env!("CARGO_BIN_EXE_tauminus-guard");
const SESSION: &str = "10000000000000000000000000000001";
const AGENT: &str = "20000000000000000000000000000002";

struct LocalHelper(PathBuf);

impl Drop for LocalHelper {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl ExpectedHelper for LocalHelper {
    fn expected<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Expected, Unavailable>> {
        Box::pin(async {
            Ok(Expected {
                version: HELPER_VERSION.into(),
                protocol: HELPER_PROTOCOL,
                sha256: format!("{:x}", Sha256::digest(fs::read(HELPER).unwrap())),
                os: std::env::consts::OS.into(),
                arch: std::env::consts::ARCH.into(),
                socket: String::new(),
            })
        })
    }
}

impl PolicySource for LocalHelper {
    fn snapshot<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Snapshot, PolicyError>> {
        Box::pin(async {
            Ok(Snapshot {
                revision: 1,
                active: true,
                allow: vec![],
                deny: vec![],
                confirm_name: None,
            })
        })
    }
}

struct End(Arc<Notify>);
impl Terminator for End {
    fn terminate(&self) {
        self.0.notify_one();
    }
}

impl BrokerTransport for LocalHelper {
    fn open<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Opened, OpenError>> {
        Box::pin(async {
            let socket = self
                .0
                .join("run/tauminus/guard/1234567890abcdef-1234567890abcdef.sock");
            let mut child = Command::new(HELPER)
                .args(["broker", "--socket"])
                .arg(&socket)
                .env_clear()
                .env("HOME", &self.0)
                .kill_on_drop(true)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let mut stdin = child.stdin.take().unwrap();
            let mut stdout = child.stdout.take().unwrap();
            let (input, mut writes) = mpsc::channel(64);
            let (events, reads) = mpsc::channel(64);
            let end = Arc::new(Notify::new());
            let stop = Arc::clone(&end);
            tokio::spawn(async move {
                let mut buf = [0; 8192];
                loop {
                    tokio::select! {
                        () = stop.notified() => break,
                        write = writes.recv() => {
                            let Some(TerminalInput::Data(bytes)) = write else { break };
                            if stdin.write_all(&bytes).await.is_err() { break }
                        }
                        read = stdout.read(&mut buf) => match read {
                            Ok(0) | Err(_) => break,
                            Ok(n) => if events.send(TerminalEvent::Output(buf[..n].to_vec())).await.is_err() { break },
                        }
                    }
                }
                drop(stdin);
                let _ = child.wait().await;
            });
            Ok(Opened {
                socket: socket.to_str().unwrap().into(),
                stream: TerminalStream {
                    input,
                    events: reads,
                    terminator: Box::new(End(end)),
                },
            })
        })
    }
}

async fn hook(live: &LiveInfo, command: &str) -> std::process::Output {
    let mut child = Command::new(HELPER)
        .args(["check", "--socket", &live.socket, "--spool", &live.spool])
        .env_clear()
        .env("TAUMINUS_AGENT", AGENT)
        .env("TAUMINUS_SESSION", SESSION)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let input =
        serde_json::json!({"cwd": "/work", "tool_name": "Bash", "tool_input":{"command": command}});
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .await
        .unwrap();
    timeout(Duration::from_secs(10), child.wait_with_output())
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test]
async fn a_real_hook_waits_for_the_locked_vault_writer_and_denies_when_the_write_fails() {
    let root = Path::new("/tmp").join(format!("tg-sealed-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let remote = Arc::new(LocalHelper(root.clone()));
    let vault = Vault::new(
        Arc::new(
            FileVaultBackend::new(
                VaultFile::new(root.join("vault.json")),
                Arc::new(OsKeychain::new()),
            )
            .with_kdf(Kdf {
                memory_kib: 19 * 1024,
                iterations: 2,
                parallelism: 1,
            }),
        ),
        DEFAULT_IDLE,
    );
    let password = || Secret::new("local fixture password".to_owned());
    vault.create(password()).await.unwrap();
    vault.recording_public_key().await.unwrap();
    vault.lock().await;

    let dir = root.join("audit");
    // A regular file where the writer needs its directory makes the first
    // actual filesystem write fail after both brokers accepted the request.
    fs::write(&dir, b"fixture").unwrap();
    let store = Arc::new(FileGuardEventStore::new(dir.clone()));
    let broker = GuardBroker::new(
        GuardDeps {
            audit: Arc::new(SealedGuardAudit::new(
                Arc::clone(&vault),
                Arc::clone(&store),
            )),
            transport: remote.clone(),
            helper: remote.clone(),
            policy: remote.clone(),
            jitter: Arc::new(|| 0.5),
            stable: Duration::from_secs(10),
        },
        0,
    );
    let host = HostId::parse("fixture").unwrap();
    broker.start(&host, 1);
    let live = timeout(Duration::from_secs(15), async {
        loop {
            if let Availability::Live(info) = broker.availability(&host) {
                return info;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("both brokers completed the handshake");
    broker
        .register(&host, AGENT, Some(SESSION), "fixture")
        .await
        .unwrap();
    let denied = hook(&live, "printf first").await;
    assert_eq!(denied.status.code(), Some(2));
    assert!(denied.stdout.is_empty());
    assert!(
        String::from_utf8(denied.stderr)
            .unwrap()
            .contains("recording-failed")
    );

    fs::remove_file(&dir).unwrap();
    for command in ["printf sealedfixtureone", "printf sealedfixturetwo"] {
        let accepted = hook(&live, command).await;
        assert!(accepted.status.success(), "{:?}", accepted.stderr);
    }
    broker.stop(&host, None);
    let locked = fs::read_dir(&dir).unwrap();
    for file in locked {
        let bytes = fs::read(file.unwrap().path()).unwrap();
        assert!(
            !bytes
                .windows(b"sealedfixture".len())
                .any(|s| s == b"sealedfixture")
        );
    }
    vault.unlock(password()).await.unwrap();
    let keys = vault.recording_keys().await.unwrap();
    let rows = store.read_session(&keys.secret, SESSION).unwrap();
    assert_eq!(
        rows.iter()
            .filter_map(|r| r.command.as_deref())
            .collect::<Vec<_>>(),
        ["printf sealedfixtureone", "printf sealedfixturetwo"]
    );
    assert!(rows.iter().all(|e| e.host == "fixture"
        && e.decision == "allowed"
        && e.agent.as_deref() == Some(AGENT)
        && e.policy_revision == Some(1)));
}

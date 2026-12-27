// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! An agent on a real host gets no secret of its login (27-R8): no password in
//! its environment and no password fill. `openssh.rs` checks with a real SSH
//! agent that no socket is forwarded to it.

#![cfg(unix)]

mod support;

use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use support::*;
use tauminus_app::ports::{
    AdmissionFence, AgentAdmission, AgentRuntimeError, Answer, BoxFuture, Credentials, OutputSink,
    Secret, SinkClosed,
};
use tauminus_app::vault::{DEFAULT_IDLE, IdentityInput, Vault};
use tauminus_app::{
    Connections, Fill, FillError, HostBook, Login, LoginSource, SavedLiveKey, SessionConfig,
    SessionManager, SshHosts,
};
use tauminus_domain::{
    Host, HostId, HostRef, IdentityId, Label, Route, SessionKind, SessionMeta, TerminalSize,
    password_prompt,
};
use tauminus_ssh::{AgentSource, HostKeyStore, RusshConnector};
use tauminus_store::vault::VaultFile;
use tauminus_store::{FileVaultBackend, JsonHostStore, OsKeychain};
use tokio::sync::watch;
use tokio::time::timeout;

struct Quiet;

impl OutputSink for Quiet {
    fn send_output(&self, _: u64, _: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }
    fn send_exit(&self, _: Option<u32>) {}
}

struct OneHost {
    login: Login,
    revision: watch::Sender<u64>,
    order: Arc<Mutex<()>>,
}

impl LoginSource for OneHost {
    fn login<'a>(&'a self, id: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        assert_eq!(id, &self.login.host);
        Box::pin(async { Ok(self.login.clone()) })
    }

    fn live_key<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<SavedLiveKey, String>> {
        Box::pin(async { Ok(SavedLiveKey::from_login(&self.login)) })
    }
}

impl AgentAdmission for OneHost {
    fn admit<'a>(
        &'a self,
        host: &'a HostId,
    ) -> BoxFuture<'a, Result<AdmissionFence, AgentRuntimeError>> {
        assert_eq!(host, &self.login.host);
        Box::pin(async {
            Ok(AdmissionFence::new(
                self.revision.subscribe(),
                self.order.clone(),
            ))
        })
    }
}

/// The agent: it checks its environment, asks as sudo does, and writes only
/// whether it got the user's line. It gives up when nothing comes.
const RECEIVER: &str = r#"set -eu
stty -echo
if env | grep -Fq -e 'fixture-login-password' -e 'fixture-228-fill'; then exit 1; fi
IFS= read -r -t 30 ready
[ "$ready" = "ready" ]
printf '\r\nprompt-%s\r\n[sudo] password for %s: ' "$2" "$1"
IFS= read -r -t 30 line
if [ "$line" = "$2" ]; then printf 'clean\n'; else printf 'unexpected\n'; fi > "$2.tmp"
mv "$2.tmp" "$2"
"#;

async fn wait_for(path: &Path) {
    timeout(Duration::from_secs(30), async {
        while !path.is_file() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the agent wrote what it received");
}

#[tokio::test]
#[expect(
    clippy::too_many_lines,
    reason = "one launch, input and relaunch story against a real host"
)]
async fn a_plain_agent_receives_only_user_input_on_each_launch() {
    let Some(sshd) = sshd_binary() else {
        return;
    };
    let home = Scratch::new("fill");
    keygen(&home.0, &["-q", "-t", "ed25519", "-N", "", "-f", "id"]);
    let public = home.path("id.pub");
    let sshd = Sshd::start(&sshd, &[&public], None, SshdOptions::default());
    let auth = key_auth(&[home.path("id")]);
    let target = target(sshd.endpoint(), vec![], Route::Direct, auth);
    // sshd takes the key. The password is there to be looked for.
    let credentials = Credentials {
        password: Some(String::from("fixture-login-password").into()),
        ..Credentials::default()
    };
    let host_id = HostId::parse("fill-receiver").unwrap();
    let source = Arc::new(OneHost {
        login: Login::new(host_id.clone(), target, None, Arc::new(credentials)),
        revision: watch::Sender::new(0),
        order: Arc::default(),
    });

    let vault = Vault::new(
        Arc::new(FileVaultBackend::new(
            VaultFile::new(home.path("vault.json")),
            Arc::new(OsKeychain::new()),
        )),
        DEFAULT_IDLE,
    );
    vault
        .create(Secret::new("fixture-228-master".into()))
        .await
        .unwrap();
    let identity = vault
        .save_identity(IdentityInput {
            name: "fill receiver".into(),
            password: Some(Secret::new("fixture-228-fill".into())),
            ..Default::default()
        })
        .await
        .unwrap();
    let endpoint = source.login.target.destination.clone();
    let mut saved = Host::new(
        host_id.clone(),
        Label::parse("Fill receiver").unwrap(),
        endpoint.host.clone(),
    );
    saved.settings.identity = Some(IdentityId::parse(&identity).unwrap());
    let hosts = Arc::new(
        HostBook::open(Arc::new(JsonHostStore::new(home.path("hosts.json"))))
            .await
            .unwrap(),
    );
    hosts.edit(|book| book.put_host(saved)).await.unwrap();
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let fill = Fill::new(Arc::clone(&sessions), hosts, vault);

    let connector = RusshConnector::new(
        HostKeyStore::new(vec![], home.path("known_hosts")),
        Some(home.0.clone()),
        AgentSource::None,
    );
    let access = SshHosts::new(
        source.clone(),
        Arc::new(Connections::new(Arc::new(connector))),
    );
    access.set_agent_admission(source.clone());
    let host = HostRef::Saved(host_id);
    let trust = ScriptedPrompter::new(vec![Answer::TrustHostKey { remember: true }]);
    access.connect(&host, trust).await.unwrap();

    let script = home.path("fill-receiver.sh");
    fs::write(&script, RECEIVER).unwrap();
    let size = TerminalSize::new(80, 24).unwrap();
    for phase in ["first", "second"] {
        let command = format!(
            "cd {} && exec /bin/bash {} {} {phase}",
            home.0.display(),
            script.display(),
            endpoint.user,
        );
        let terminal = access
            .open_plain_agent(&host, None, size, &command, None)
            .await
            .unwrap();
        let mut meta = SessionMeta::of(SessionKind::Ssh);
        meta.agent = true;
        let slot = sessions.reserve().unwrap().with_size(size);
        let stream = sessions.attach(slot, terminal, Quiet, meta);
        assert!(sessions.meta(stream).unwrap().agent);
        sessions.write(stream, b"ready\r".to_vec()).await.unwrap();
        let banner = format!("prompt-{phase}");
        let seen = timeout(Duration::from_secs(30), async {
            loop {
                let (tail, seen) = sessions.tail(stream).unwrap();
                if String::from_utf8_lossy(&tail).contains(&banner)
                    && password_prompt(&tail)
                        .is_some_and(|p| p.asks_for(endpoint.user.as_str(), endpoint.host.as_str()))
                {
                    break seen;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the agent displayed this launch's matching login prompt");
        let offered = fill.offer(stream).await;
        let typed = fill.type_password(stream, seen).await;
        sessions
            .write(stream, format!("{phase}\r").into_bytes())
            .await
            .unwrap();
        let result = home.path(phase);
        wait_for(&result).await;
        assert_eq!(fs::read(result).unwrap(), b"clean\n");
        assert!(matches!(offered, Err(FillError::AgentPane)));
        assert!(matches!(typed, Err(FillError::AgentPane)));
    }
}

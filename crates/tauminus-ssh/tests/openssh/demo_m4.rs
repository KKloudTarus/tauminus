// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The M4 demo over an SSH connection to an independently started tmux.
use super::*;
use tauminus_app::inventory::{Reason, ScanFacts, SessionScanner};
use tauminus_app::ports::{BoxFuture, ExecRequest, HostExec};
use tauminus_app::{AttachedHow, Change, LiveKey, Login, LoginSource, TmuxError};
use tauminus_domain::{
    HostId, HostRef, Label, OsFamily, Placement, ProjectId, ProjectList, ProjectOrigin,
};
use tauminus_runtime::TmuxScanner;

struct DemoLogin(Login);

impl LoginSource for DemoLogin {
    fn login<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<Login, String>> {
        Box::pin(async { Ok(self.0.clone()) })
    }
    fn live_key<'a>(&'a self, _: &'a HostId) -> BoxFuture<'a, Result<LiveKey, String>> {
        Box::pin(async { Ok(LiveKey::of(&self.0)) })
    }
}

async fn scan(rig: &AttachRig) -> Result<ScanFacts, Reason> {
    let host = HostRef::Saved(rig.host.clone());
    let mut request = ExecRequest::new(TmuxScanner.argv(OsFamily::Posix).unwrap());
    request.live_only = true;
    let lease = rig.access.install_lease(&host).await.unwrap();
    let output = lease.run(&host, request).await.unwrap();
    TmuxScanner.parse(&host, OsFamily::Posix, &output)
}

async fn relaunch(rig: &mut AttachRig) {
    rig.connections = Arc::new(tauminus_app::Connections::new(Arc::new(
        rig.client.connector.clone(),
    )));
    rig.sessions = Arc::new(tauminus_app::SessionManager::new(
        tauminus_app::SessionConfig::default(),
    ));
    rig.tmux = tauminus_app::TmuxSessions::new(Arc::clone(&rig.sessions));
    rig.access = tauminus_app::SshHosts::new(
        Arc::new(DemoLogin(rig.login.clone())),
        Arc::clone(&rig.connections),
    );
    rig.access
        .connect(
            &HostRef::Saved(rig.host.clone()),
            prompter(&ScriptedPrompter::trust()),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn demo_m4_manually_started_session_survives_detach_and_relaunch() {
    let Some(sshd) = sshd_binary() else { return };
    let Some(program) = which("tmux") else {
        assert!(
            std::env::var_os("CI").is_none() || !cfg!(target_os = "linux"),
            "CI needs tmux"
        );
        return;
    };
    let mut rig =
        AttachRig::with_sshd_config(&sshd, &program, vec!["Subsystem sftp internal-sftp".into()]);
    let directory = rig.scratch.join("demo project");
    std::fs::create_dir(&directory).unwrap();
    let id = ProjectId::parse("demo").unwrap();
    let mut projects = ProjectList::default();
    projects
        .add(
            id.clone(),
            HostRef::Saved(rig.host.clone()),
            HostPath::parse(OsFamily::Posix, directory.to_str().unwrap()).unwrap(),
            Label::parse("demo").unwrap(),
            ProjectOrigin::Manual,
        )
        .unwrap();
    rig.isolated
        .run(&[
            "new-session",
            "-d",
            "-s",
            "build",
            "-c",
            directory.to_str().unwrap(),
        ])
        .await;
    relaunch(&mut rig).await;
    let facts = scan(&rig).await.unwrap();
    let [record] = facts.sessions.as_slice() else {
        panic!("expected one session: {facts:?}")
    };
    assert_eq!(record.session.name, "build");
    assert_eq!(
        tauminus_domain::place(
            &record.session,
            &projects,
            &std::collections::BTreeMap::new()
        ),
        Placement::Project {
            id,
            confirmed: false
        }
    );
    let key = &record.session.key;
    let witness = record.witness;
    assert_eq!(rig.identity("build").await, Some((key.clone(), witness)));
    for _ in 0..2 {
        let attached = rig.attach(key, witness, Collect::default()).await.unwrap();
        let AttachedHow::Control(client) = attached.how else {
            panic!("expected a control client")
        };
        assert!(matches!(
            rig.attach(key, witness, Collect::default()).await,
            Err(TmuxError::AlreadyOpen)
        ));
        rig.tmux.detach(client.control).unwrap();
        tokio::time::timeout(Duration::from_secs(10), async {
            while rig.tmux.is_open(key) {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(rig.names().await, "build");
        relaunch(&mut rig).await;
    }
    // ENOTDIR prevents reading tmux even when the test runs as root.
    let sockets = &rig.isolated.sockets;
    let held = sockets.with_extension("live");
    std::fs::rename(sockets, &held).unwrap();
    std::fs::write(sockets, b"not a socket directory").unwrap();
    let failed = scan(&rig).await;
    std::fs::remove_file(sockets).unwrap();
    std::fs::rename(&held, sockets).unwrap();
    assert_eq!(failed, Err(Reason::RuntimeFailed));
    assert_eq!(scan(&rig).await.unwrap().sessions[0].session.key, *key);
    rig.isolated.kill().await;
    rig.start("build").await;
    assert_ne!(rig.identity("build").await.unwrap().0, *key);
    assert!(matches!(
        rig.attach(key, witness, Collect::default()).await,
        Err(TmuxError::Changed(Change::InstanceChanged))
    ));
    assert_eq!(rig.names().await, "build");
    assert_eq!(scan(&rig).await.unwrap().sessions[0].attached, 0);
}

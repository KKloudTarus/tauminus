// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! The first Mosh session after the app was opened from Finder waits until the
//! user's `PATH` is read (ADR 0054). In a process of its own: that `PATH` is
//! one for the whole process.

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tauminus_app::ports::{
    Answer, BoxFuture, ConnectError, Credentials, LaunchError, OutputSink, Prompt, Prompter,
    PtyLauncher, ScriptOutcome, SinkClosed, SshConnection, SshConnector, TerminalStream,
};
use tauminus_app::{
    Login, MoshOpenError, MoshSessions, SessionConfig, SessionManager, search_path,
};
use tauminus_domain::{
    AuthOptions, Endpoint, HostId, HostName, LocalShell, Route, SshTarget, TerminalSize, UserName,
};
use tauminus_mosh::NativeMoshClient;

/// Remembers that a connection was asked for, and makes none.
#[derive(Default)]
struct Connector(AtomicBool);

impl SshConnector for Connector {
    fn connection<'a>(
        &'a self,
        _target: &'a SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _forward_agent: bool,
    ) -> BoxFuture<'a, Result<Arc<dyn SshConnection>, ConnectError>> {
        Box::pin(async { Err(ConnectError::Cancelled) })
    }

    fn run_script<'a>(
        &'a self,
        _target: &'a SshTarget,
        _prompter: Arc<dyn Prompter>,
        _credentials: Arc<Credentials>,
        _script: &'a str,
    ) -> BoxFuture<'a, Result<ScriptOutcome, ConnectError>> {
        self.0.store(true, Ordering::SeqCst);
        Box::pin(async { Err(ConnectError::Cancelled) })
    }
}

struct Unused;

impl PtyLauncher for Unused {
    fn launch(
        &self,
        _shell: &LocalShell,
        _size: TerminalSize,
    ) -> Result<TerminalStream, LaunchError> {
        unreachable!("no server answered")
    }
}

impl OutputSink for Unused {
    fn send_output(&self, _: u64, _batch: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }

    fn send_exit(&self, _code: Option<u32>) {}
}

impl Prompter for Unused {
    fn ask(&self, _prompt: Prompt) -> BoxFuture<'_, Answer> {
        Box::pin(async { Answer::Cancel })
    }
}

#[tokio::test]
async fn the_first_session_finds_a_client_only_the_users_shell_knows() {
    let bin = std::env::temp_dir().join(format!("tauminus-mosh-login-{}", std::process::id()));
    std::fs::create_dir_all(&bin).unwrap();
    let client = bin.join("mosh-client");
    std::fs::write(&client, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();

    let connector = Arc::new(Connector::default());
    let mosh = MoshSessions::new(
        Arc::clone(&connector) as Arc<dyn SshConnector>,
        Arc::new(NativeMoshClient::new(Arc::new(Unused))),
        Arc::new(SessionManager::new(SessionConfig::default())),
    );
    let destination = Endpoint::new(
        UserName::parse("ops").unwrap(),
        HostName::parse("db.example").unwrap(),
        22,
    )
    .unwrap();
    let login = Login::new(
        HostId::parse("db").unwrap(),
        SshTarget::new(destination, vec![], Route::Direct, AuthOptions::default()).unwrap(),
        None,
        Arc::default(),
    );

    let reading = search_path::begin(Duration::from_secs(600));
    let size = TerminalSize::new(80, 24).unwrap();
    let (opened, ()) = tokio::join!(
        mosh.open_saved(&login, size, Unused, Arc::new(Unused)),
        async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            // Also on a machine that has a client in one of the usual folders.
            assert!(!connector.0.load(Ordering::SeqCst), "did not wait");
            reading.found(bin.clone().into());
        }
    );
    assert!(
        matches!(opened, Err(MoshOpenError::Connect(ConnectError::Cancelled))),
        "{opened:?}"
    );
    assert!(connector.0.load(Ordering::SeqCst));
    std::fs::remove_dir_all(bin).unwrap();
}

// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

//! Fast regression check. The release check in `ci/relay_canary.py` additionally
//! crosses a network interface and inspects the relay's logs and storage.

use std::{process::Stdio, sync::Arc, time::Duration};

use tauminus_app::{
    SessionConfig, SessionManager,
    ports::{OutputSink, SinkClosed, TerminalEvent, TerminalStream, Terminator},
};
use tauminus_domain::SessionMeta;
use tauminus_runtime::watch::{WatchHost, WatchOutput};
use tokio::{
    io::{AsyncBufReadExt as _, BufReader},
    net::{TcpListener, TcpStream},
    process::Command,
    sync::mpsc,
    time::timeout,
};
use tokio_rustls::rustls::{
    RootCertStore,
    pki_types::{CertificateDer, PrivateKeyDer, ServerName, pem::PemObject as _},
};

#[path = "../src/watch/tests/identities.rs"]
mod identities;

struct Desktop;

impl Terminator for Desktop {
    fn terminate(&self) {}
}

impl OutputSink for Desktop {
    fn send_output(&self, _: Vec<u8>) -> Result<(), SinkClosed> {
        Ok(())
    }
    fn send_exit(&self, _: Option<u32>) {}
}

#[tokio::test]
async fn the_host_still_authenticates_the_device_through_the_relay() {
    timeout(Duration::from_secs(20), check_watch())
        .await
        .unwrap();
}

async fn check_watch() {
    use identities::{CA, HOST, HOST_KEY, PHONE, PHONE_KEY, TABLET, TABLET_KEY};
    let cert = |pem: &str| CertificateDer::from_pem_slice(pem.as_bytes()).unwrap();
    let key = |pem: &str| PrivateKeyDer::from_pem_slice(pem.as_bytes()).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert(CA)).unwrap();
    let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
    let (events, rx) = mpsc::channel(4);
    let (tx, _input) = mpsc::channel(4);
    let session = sessions.attach(
        sessions.reserve().unwrap(),
        TerminalStream {
            events: rx,
            input: tx,
            terminator: Box::new(Desktop),
        },
        Desktop,
        SessionMeta::local(),
    );
    let host =
        WatchHost::install(sessions, roots.clone(), vec![cert(HOST)], key(HOST_KEY)).unwrap();
    let grant = host.allow(&cert(PHONE), session).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut relay = Command::new(env!("CARGO_BIN_EXE_tauminus-relay"))
        .arg("127.0.0.1:0")
        .arg(listener.local_addr().unwrap().to_string())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(relay.stdout.take().unwrap()).lines();
    let ready = lines.next_line().await.unwrap().unwrap();
    let address = ready.strip_prefix("LISTENING ").unwrap();
    for (peer, secret) in [(TABLET, TABLET_KEY), (PHONE, PHONE_KEY)] {
        let socket = TcpStream::connect(address).await.unwrap();
        let (upstream, _) = listener.accept().await.unwrap();
        let service = host.clone();
        let serving = tokio::spawn(async move { service.serve(upstream).await });
        let view = WatchOutput::connect(
            socket,
            ServerName::try_from("localhost").unwrap(),
            roots.clone(),
            vec![cert(peer)],
            key(secret),
            grant,
        )
        .await;
        if peer == TABLET {
            assert!(view.is_err());
            assert!(serving.await.unwrap().is_err());
            continue;
        }
        let (_, mut phone) = view.unwrap();
        let output = b"terminal-output-canary";
        events
            .send(TerminalEvent::Output(output.to_vec()))
            .await
            .unwrap();
        assert_eq!(phone.next_chunk().await.unwrap(), output);
        host.revoke(&cert(PHONE)).await;
        assert!(phone.next_chunk().await.is_err());
        assert!(serving.await.unwrap().is_err());
    }
    relay.kill().await.unwrap();
    let log = relay.wait_with_output().await.unwrap().stderr;
    assert!(
        !String::from_utf8(log)
            .unwrap()
            .contains("terminal-output-canary")
    );
}

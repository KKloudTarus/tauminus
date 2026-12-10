// SPDX-FileCopyrightText: 2026 Tauminus contributors
// SPDX-License-Identifier: GPL-3.0-or-later

use super::*;
use rustls::pki_types::pem::PemObject as _;
use tauminus_app::SessionConfig;
use tauminus_app::ports::{
    OutputSink, SinkClosed, TerminalEvent, TerminalInput, TerminalStream, Terminator,
};
use tauminus_domain::SessionMeta;
use tokio::{net::TcpListener, sync::mpsc, task::JoinHandle};
use tokio_rustls::rustls;

mod identities;
use identities::{CA, HOST, HOST_KEY, PHONE, PHONE_KEY, TABLET, TABLET_KEY};

fn cert(pem: &str) -> CertificateDer<'static> {
    CertificateDer::from_pem_slice(pem.as_bytes()).unwrap()
}
fn key(pem: &str) -> PrivateKeyDer<'static> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes()).unwrap()
}
fn roots() -> RootCertStore {
    let mut roots = RootCertStore::empty();
    roots.add(cert(CA)).unwrap();
    roots
}

struct Noop;
impl Terminator for Noop {
    fn terminate(&self) {}
}
struct Sink(mpsc::UnboundedSender<Vec<u8>>);
impl OutputSink for Sink {
    fn send_output(&self, data: Vec<u8>) -> Result<(), SinkClosed> {
        self.0.send(data).map_err(|_| SinkClosed)
    }
    fn send_exit(&self, _: Option<u32>) {}
}

struct Running {
    id: SessionId,
    events: mpsc::Sender<TerminalEvent>,
    input: mpsc::Receiver<TerminalInput>,
    desktop: mpsc::UnboundedReceiver<Vec<u8>>,
}

fn session(sessions: &SessionManager) -> Running {
    let (events, events_rx) = mpsc::channel(8);
    let (input_tx, input) = mpsc::channel(8);
    let (sink, desktop) = mpsc::unbounded_channel();
    let id = sessions.attach(
        sessions.reserve().unwrap(),
        TerminalStream {
            events: events_rx,
            input: input_tx,
            terminator: Box::new(Noop),
        },
        Sink(sink),
        SessionMeta::local(),
    );
    Running {
        id,
        events,
        input,
        desktop,
    }
}

impl Running {
    async fn emit(&mut self, bytes: &[u8]) {
        self.events
            .send(TerminalEvent::Output(bytes.to_vec()))
            .await
            .unwrap();
        assert_eq!(self.desktop.recv().await.unwrap(), bytes);
    }
}

#[derive(Clone)]
struct Host {
    service: WatchHost,
    listener: Arc<TcpListener>,
}

impl Host {
    async fn peer(
        &self,
        name: &str,
        pem: &str,
        secret: &str,
        target: WatchTarget,
    ) -> (
        io::Result<(Vec<u8>, WatchOutput)>,
        JoinHandle<io::Result<()>>,
    ) {
        let listener = Arc::clone(&self.listener);
        let service = self.service.clone();
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            service.serve(socket).await
        });
        let socket = TcpStream::connect(self.listener.local_addr().unwrap())
            .await
            .unwrap();
        let view = WatchOutput::connect(
            socket,
            ServerName::try_from(name.to_owned()).unwrap(),
            roots(),
            vec![cert(pem)],
            key(secret),
            target,
        )
        .await;
        (view, server)
    }
}

#[tokio::test]
async fn authenticated_endpoints_enforce_watch_grants_and_interrupt_idle_views() {
    timeout(Duration::from_secs(15), async {
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let mut target = session(&sessions);
        let mut other = session(&sessions);
        let host = Host {
            service: WatchHost::install(
                Arc::clone(&sessions),
                roots(),
                vec![cert(HOST)],
                key(HOST_KEY),
            )
            .unwrap(),
            listener: Arc::new(TcpListener::bind(("127.0.0.1", 0)).await.unwrap()),
        };
        target.emit(b"target history").await;
        other.emit(b"separate session").await;
        let allowed = host.service.allow(&cert(PHONE), target.id).unwrap();
        let (foreign_peer, rejected) = host.peer("localhost", TABLET, TABLET_KEY, allowed).await;
        assert!(foreign_peer.is_err());
        assert!(rejected.await.unwrap().is_err());
        let (foreign_session, rejected) = host
            .peer(
                "localhost",
                PHONE,
                PHONE_KEY,
                WatchTarget {
                    session: other.id,
                    ..allowed
                },
            )
            .await;
        assert!(foreign_session.is_err());
        assert!(rejected.await.unwrap().is_err());
        let (wrong_server, rejected) = host.peer("wrong.example", PHONE, PHONE_KEY, allowed).await;
        assert!(wrong_server.is_err());
        assert!(rejected.await.unwrap().is_err());

        let (phone, served) = host.peer("localhost", PHONE, PHONE_KEY, allowed).await;
        let (tail, mut phone) = phone.unwrap();
        assert_eq!(tail, b"target history");
        other.emit(b"never forwarded").await;
        target.emit(b"live target").await;
        assert_eq!(phone.next_chunk().await.unwrap(), b"live target");

        // Neither transport receives a byte from the runtime while this revocation runs.
        host.service.revoke(&cert(PHONE)).await;
        assert!(served.await.unwrap().is_err());
        assert!(phone.next_chunk().await.is_err());
        let (again, rejected) = host.peer("localhost", PHONE, PHONE_KEY, allowed).await;
        assert!(again.is_err());
        assert!(rejected.await.unwrap().is_err());

        let tablet_target = host.service.allow(&cert(TABLET), other.id).unwrap();
        let (tablet, served) = host
            .peer("localhost", TABLET, TABLET_KEY, tablet_target)
            .await;
        let (tail, mut tablet) = tablet.unwrap();
        assert_eq!(tail, b"separate sessionnever forwarded");
        tablet.0.write_all(&[1]).await.unwrap();
        tablet.0.flush().await.unwrap();
        assert_eq!(
            served.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(tablet.next_chunk().await.is_err());
        assert!(matches!(
            target.input.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
        assert!(matches!(
            other.input.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reconnect_requires_the_runtime_that_issued_the_watch_target() {
    timeout(Duration::from_secs(15), async {
        let make_host = |sessions: Arc<SessionManager>| {
            WatchHost::install(sessions, roots(), vec![cert(HOST)], key(HOST_KEY)).unwrap()
        };
        let listener = Arc::new(TcpListener::bind(("127.0.0.1", 0)).await.unwrap());
        let first = Arc::new(SessionManager::new(SessionConfig::default()));
        let mut original = session(&first);
        let original_id = original.id;
        let host = Host {
            service: make_host(first),
            listener: Arc::clone(&listener),
        };
        let old = host.service.allow(&cert(PHONE), original_id).unwrap();
        original.emit(b"original process").await;
        let (view, worker) = host.peer("localhost", PHONE, PHONE_KEY, old).await;
        let (tail, viewer) = view.unwrap();
        assert_eq!(tail, b"original process");
        drop(viewer);
        let _ = worker.await.unwrap();
        drop(host);
        drop(original);

        // The replacement serves the same address and certificate, reuses the
        // same numeric session and explicitly grants the same device access.
        let replacement = Arc::new(SessionManager::new(SessionConfig::default()));
        let mut live = session(&replacement);
        assert_eq!(live.id, original_id);
        let host = Host {
            service: make_host(replacement),
            listener,
        };
        let fresh = host.service.allow(&cert(PHONE), live.id).unwrap();
        live.emit(b"replacement-only history").await;
        let (stale, worker) = host.peer("localhost", PHONE, PHONE_KEY, old).await;
        assert!(stale.is_err());
        assert_eq!(
            worker.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let (view, worker) = host.peer("localhost", PHONE, PHONE_KEY, fresh).await;
        let (tail, mut viewer) = view.unwrap();
        assert_eq!(tail, b"replacement-only history");
        live.emit(b"new output").await;
        assert_eq!(viewer.next_chunk().await.unwrap(), b"new output");
        host.service.revoke(&cert(PHONE)).await;
        assert!(worker.await.unwrap().is_err());
        assert!(viewer.next_chunk().await.is_err());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn quiet_views_expire_individually_and_preserve_other_grants() {
    timeout(Duration::from_secs(15), async {
        let sessions = Arc::new(SessionManager::new(SessionConfig::default()));
        let mut quiet = session(&sessions);
        let mut live = session(&sessions);
        let mut service =
            WatchHost::install(sessions, roots(), vec![cert(HOST)], key(HOST_KEY)).unwrap();
        service.idle_timeout = Duration::from_secs(1);
        let host = Host {
            service,
            listener: Arc::new(TcpListener::bind(("127.0.0.1", 0)).await.unwrap()),
        };
        let target = host.service.allow(&cert(PHONE), quiet.id).unwrap();
        let other = host.service.allow(&cert(TABLET), live.id).unwrap();
        let same_peer_active = host.service.allow(&cert(PHONE), live.id).unwrap();
        let (active, active_worker) = host
            .peer("localhost", PHONE, PHONE_KEY, same_peer_active)
            .await;
        let (_, mut active_phone) = active.unwrap();
        quiet.emit(b"quiet history").await;
        let mut quiet_views = Vec::new();
        for _ in 1..MAX_PEER_WATCHES {
            let (result, worker) = host.peer("localhost", PHONE, PHONE_KEY, target).await;
            let (tail, viewer) = result.unwrap();
            assert_eq!(tail, b"quiet history");
            quiet_views.push((viewer, worker));
        }
        let (over_limit, worker) = host.peer("localhost", PHONE, PHONE_KEY, target).await;
        assert!(over_limit.is_err());
        assert_eq!(
            worker.await.unwrap().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let (result, tablet_worker) = host.peer("localhost", TABLET, TABLET_KEY, other).await;
        let (_, mut tablet) = result.unwrap();
        loop {
            live.emit(b"other view still open").await;
            assert_eq!(
                active_phone.next_chunk().await.unwrap(),
                b"other view still open"
            );
            assert_eq!(tablet.next_chunk().await.unwrap(), b"other view still open");
            if quiet_views.iter().all(|(_, worker)| worker.is_finished()) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        for (mut viewer, worker) in quiet_views {
            assert_eq!(
                worker.await.unwrap().unwrap_err().kind(),
                io::ErrorKind::TimedOut
            );
            assert!(viewer.next_chunk().await.is_err());
        }
        let (result, fresh_worker) = host.peer("localhost", PHONE, PHONE_KEY, target).await;
        let (tail, mut reconnect) = result.unwrap();
        assert_eq!(tail, b"quiet history");
        quiet.emit(b"reconnected").await;
        assert_eq!(reconnect.next_chunk().await.unwrap(), b"reconnected");
        // Explicit device revocation closes the reconnected view only.
        host.service.revoke(&cert(PHONE)).await;
        assert!(fresh_worker.await.unwrap().is_err());
        assert!(reconnect.next_chunk().await.is_err());
        assert!(active_worker.await.unwrap().is_err());
        assert!(active_phone.next_chunk().await.is_err());
        let (revoked, worker) = host.peer("localhost", PHONE, PHONE_KEY, target).await;
        assert!(revoked.is_err());
        assert!(worker.await.unwrap().is_err());
        live.emit(b"other device after revocation").await;
        assert_eq!(
            tablet.next_chunk().await.unwrap(),
            b"other device after revocation"
        );
        drop(tablet);
        let _ = tablet_worker.await.unwrap();
    })
    .await
    .unwrap();
}
